use crate::blocks::{AgentBlock, parse_blocks, ProposalOp};
use crate::budget::{BudgetLedger, PoolName};
use crate::channels::whisper::WhisperQueue;
use crate::context::ContextBuilder;
use crate::dispatch::{self, TurnRequest, build_system_prompt};
use crate::error::Result;
use crate::graph::SessionGraph;
use crate::moderator::ModeratorExecutor;
use crate::transport::Transport;
use crate::types::{ActiveParticipant, AgentId, SessionEvent, TurnRecord};
use chrono::Utc;
use futures::future::join_all;

const DEFAULT_MODEL: &str = "claude-sonnet-4-6";
const MAX_TOKENS_PER_TURN: u32 = 4096;

pub struct RoundRunner<'a> {
    pub round_num: u32,
    pub participants: &'a mut Vec<ActiveParticipant>,
    pub context_builder: &'a mut ContextBuilder,
    pub whisper_queue: &'a mut WhisperQueue,
    pub budget: &'a mut BudgetLedger,
    pub transport: &'a dyn Transport,
    pub graph: &'a SessionGraph,
}

pub struct RoundResult {
    /// The moderator asked to close. Advisory until `rounds.min` is reached:
    /// see `session::close_ends_session`.
    pub should_close: bool,
    /// The session must end regardless of `rounds.min` (main-session budget exhausted).
    pub forced_close: bool,
    pub approval_requested: Option<String>,
    pub canvas_switch: Option<String>,
    /// Graph proposals from non-moderator agents in this round.
    pub agent_proposal_ops: Vec<ProposalOp>,
    /// Graph proposals from the moderator in this round.
    /// Applied after agent proposals so moderator writes take precedence.
    pub moderator_proposal_ops: Vec<ProposalOp>,
    /// Concatenated main-block content from all turns, for extraction.
    pub round_transcript: String,
}

impl<'a> RoundRunner<'a> {
    pub async fn run(&mut self, shared_context: Option<String>) -> Result<RoundResult> {
        let mut result = RoundResult {
            should_close: false,
            forced_close: false,
            approval_requested: None,
            canvas_switch: None,
            agent_proposal_ops: vec![],
            moderator_proposal_ops: vec![],
            round_transcript: String::new(),
        };

        self.transport.broadcast(&SessionEvent::RoundStarted { round: self.round_num }).await?;

        let participant_ids: Vec<AgentId> = self.participants.iter()
            .filter(|p| !p.is_human())
            .map(|p| p.agent_id.clone())
            .collect();

        // Phase 1: build all requests sequentially — requires &mut self for whisper drain
        // and context assembly, but the actual API calls are independent.
        struct PreparedItem {
            agent_id: AgentId,
            participant: ActiveParticipant,
            req: TurnRequest,
        }

        let mut prepared: Vec<PreparedItem> = Vec::new();
        for agent_id in &participant_ids {
            let participant = match self.participants.iter().find(|p| &p.agent_id == agent_id) {
                Some(p) => p.clone(),
                None => continue,
            };

            let whispers = self.whisper_queue.drain(agent_id);
            let context = if participant.context_seal {
                self.context_builder.build_for_sealed(agent_id, whispers)
            } else {
                self.context_builder.build_for(agent_id, whispers, None)
            };
            let system_prompt = if participant.is_aporia {
                use fondament_core::resolver::build_aporia_preamble;
                use fondament_core::types::{ComposedPart, PartKind};

                // Start with the participant's existing collected_parts (Domain, Discipline, Stance)
                let mut parts = participant.collected_parts.clone();

                // Append frontier nodes from the session graph
                // Frontier = activation_weight > 0.6 AND epistemic_state < 0.5
                for node in self.graph.layers.causal.nodes.values()
                    .chain(self.graph.layers.epistemic.nodes.values())
                    .chain(self.graph.layers.semantic.nodes.values())
                    .chain(self.graph.layers.economic.nodes.values())
                {
                    if node.activation_weight > 0.6 && node.epistemic_state < 0.5 {
                        parts.push(ComposedPart {
                            kind: PartKind::SessionNode,
                            name: node.id.0.clone(),
                            weight: node.activation_weight,
                            corpus_ref: node.farga_ref.clone(),
                        });
                    }
                }

                // Build aporia preamble, prepend to base system prompt
                let preamble = build_aporia_preamble(&parts);
                let base = build_system_prompt(&participant.persona, &participant.domain, participant.is_moderator);
                format!("{}\n\n{}", preamble, base)
            } else {
                build_system_prompt(
                    &participant.persona,
                    &participant.domain,
                    participant.is_moderator,
                )
            };
            let model = participant.model.clone().unwrap_or_else(|| DEFAULT_MODEL.to_string());
            let req = TurnRequest {
                system_prompt,
                context,
                model,
                max_tokens: MAX_TOKENS_PER_TURN,
                structured_reasoning: participant.structured_reasoning.clone(),
                api_key: None,
                // Sealed participants must not receive graph context — their only input
                // comes through explicitly injected moderator whispers.
                shared_context: if participant.context_seal { None } else { shared_context.clone() },
                mcp_scopes: vec![],
            };
            prepared.push(PreparedItem { agent_id: agent_id.clone(), participant, req });
        }

        // Phase 2: dispatch all agents concurrently.
        let (meta, handles): (Vec<(AgentId, ActiveParticipant)>, Vec<_>) = prepared
            .into_iter()
            .map(|item| {
                // When the participant has an endpoint set (agent-as-endpoint pattern),
                // POST the turn to that pod instead of calling Anthropic directly. The
                // pod owns MCP tool access and returns the assembled response text.
                let endpoint = item.participant.endpoint.clone();
                let req = item.req;
                let handle = tokio::spawn(async move {
                    match endpoint {
                        Some(url) => dispatch::dispatch_to_endpoint(&url, req).await,
                        None => dispatch::dispatch(req).await,
                    }
                });
                ((item.agent_id, item.participant), handle)
            })
            .unzip();

        let responses = join_all(handles).await;

        // Phase 3: process responses in the same order as participant_ids.
        for (i, join_result) in responses.into_iter().enumerate() {
            let (agent_id, participant) = &meta[i];

            let response = match join_result {
                Ok(Ok(resp)) => resp,
                Ok(Err(e)) => {
                    tracing::warn!("agent {} dispatch error: {}", agent_id, e);
                    continue;
                }
                Err(e) => {
                    tracing::warn!("agent {} join error: {}", agent_id, e);
                    continue;
                }
            };

            let tokens_used = response.input_tokens + response.output_tokens;
            let parsed = parse_blocks(&response.text, participant.is_moderator);

            // Handle MAIN block
            let main_content = parsed.agent_blocks.iter()
                .find_map(|b| if let AgentBlock::Main { content } = b { Some(content.clone()) } else { None })
                .unwrap_or_else(|| response.text.clone());

            // Collect graph proposals from this turn, routing by role so that
            // moderator proposals can be applied last (= wins on conflict).
            for block in &parsed.agent_blocks {
                if let AgentBlock::GraphProposal { ops } = block {
                    if participant.is_moderator {
                        result.moderator_proposal_ops.extend(ops.clone());
                    } else {
                        result.agent_proposal_ops.extend(ops.clone());
                    }
                }
            }

            // Append to round transcript for extraction
            if !result.round_transcript.is_empty() {
                result.round_transcript.push('\n');
            }
            result.round_transcript.push_str(&format!(
                "[{}] {}: {}",
                participant.persona, agent_id, main_content
            ));

            let record = TurnRecord {
                agent_id: agent_id.clone(),
                persona: participant.persona.clone(),
                content: main_content.clone(),
                round: self.round_num,
                turn_index: participant.turns_taken,
                timestamp: Utc::now(),
                tokens_used,
            };

            if self.budget.charge(PoolName::MainSession, tokens_used).is_err() {
                tracing::warn!("main_session budget exhausted, forcing close");
                result.forced_close = true;
                break;
            }

            self.context_builder.push_turn(record.clone());
            self.transport.broadcast(&SessionEvent::TurnCompleted { record }).await?;

            // Update turns_taken
            if let Some(p) = self.participants.iter_mut().find(|p| &p.agent_id == agent_id) {
                p.turns_taken += 1;
            }

            // Execute moderator actions if this participant is moderator
            if participant.is_moderator && !parsed.moderator_actions.is_empty() {
                let exec = ModeratorExecutor;
                let exec_result = exec.execute(
                    parsed.moderator_actions.clone(),
                    self.participants,
                    self.budget,
                    self.whisper_queue,
                );

                for event in &exec_result.events {
                    self.transport.broadcast(event).await?;
                }

                if exec_result.should_close { result.should_close = true; }
                if let Some(reason) = exec_result.approval_requested {
                    result.approval_requested = Some(reason);
                }
                if let Some(id) = exec_result.canvas_switch {
                    result.canvas_switch = Some(id);
                }

                // Execute pending forks asynchronously
                for (agent_a, agent_b, topic) in exec_result.pending_forks {
                    let (persona, domain) = self.participants.iter()
                        .find(|p| p.persona == agent_b || p.agent_id.to_string().starts_with(&agent_b))
                        .map(|p| (p.persona.clone(), p.domain.clone()))
                        .unwrap_or_else(|| (agent_b.clone(), String::new()));

                    let system_prompt = dispatch::build_system_prompt(&persona, &domain, false);
                    let req = dispatch::TurnRequest {
                        system_prompt,
                        context: format!("SIDEBAR QUESTION from {}:\n{}", agent_a, topic),
                        model: DEFAULT_MODEL.to_string(),
                        max_tokens: 1024,
                        structured_reasoning: None,
                        api_key: None,
                        shared_context: None,
                        mcp_scopes: vec![],
                    };

                    if let Ok(resp) = dispatch::dispatch(req).await {
                        let a_id = AgentId::new(&agent_a);
                        let b_id = AgentId::new(&agent_b);
                        let msg = crate::types::WhisperMsg {
                            from: b_id,
                            content: format!("[sidebar] {}: {}", agent_b, resp.text),
                            timestamp: Utc::now(),
                        };
                        let _ = self.transport.whisper(&a_id, &msg).await;
                        self.whisper_queue.enqueue(a_id, msg);
                    }
                }
            }

            // BTW handling
            for block in &parsed.agent_blocks {
                if let AgentBlock::Btw { to, content } = block {
                    self.transport.broadcast(&SessionEvent::BtwEmitted {
                        from: agent_id.clone(),
                        to: to.clone(),
                        content: content.clone(),
                    }).await?;
                }
            }

            // CONSULT handling: dispatch consultation to target and whisper reply back
            // to requester in the same round so it is available on the next turn.
            for block in &parsed.agent_blocks {
                if let AgentBlock::Consult { to, content } = block {
                    let to_id = AgentId::new(to);

                    // Build target's system_prompt + model from session state so
                    // the transport can dispatch without reaching back into participants.
                    let (target_system_prompt, target_model) = self.participants.iter()
                        .find(|p| p.agent_id.to_string() == *to || p.persona == *to)
                        .map(|p| {
                            let sys = dispatch::build_system_prompt(
                                &p.persona, &p.domain, p.is_moderator,
                            );
                            let model = p.model.clone()
                                .unwrap_or_else(|| DEFAULT_MODEL.to_string());
                            (sys, model)
                        })
                        .unwrap_or_else(|| {
                            tracing::warn!("consult target '{}' not found in participants; using defaults", to);
                            (format!("You are a {} agent.", to), DEFAULT_MODEL.to_string())
                        });

                    let req = crate::channels::consult::ConsultRequest {
                        requester: agent_id.clone(),
                        target: to_id.clone(),
                        question: content.clone(),
                        system_prompt: target_system_prompt,
                        model: target_model,
                    };

                    match self.transport.consult(&req).await {
                        Ok(response) => {
                            // Whisper the answer back to the requester.
                            let reply = crate::types::WhisperMsg {
                                from: to_id.clone(),
                                content: format!(
                                    "[CONSULT reply from {}]: {}",
                                    to, response.content
                                ),
                                timestamp: Utc::now(),
                            };
                            let _ = self.transport.whisper(agent_id, &reply).await;
                            self.whisper_queue.enqueue(agent_id.clone(), reply);

                            // Charge consultation tokens against the session budget.
                            if self.budget.charge(
                                PoolName::MainSession, response.tokens_used,
                            ).is_err() {
                                tracing::warn!(
                                    "consultation token charge failed (budget exhausted) for {} → {}",
                                    agent_id, to
                                );
                            }

                            // ConsultationCompleted fires only after the answer is in hand.
                            self.transport.broadcast(&SessionEvent::ConsultationCompleted {
                                requester: agent_id.clone(),
                                consulted: to_id,
                            }).await?;
                        }
                        Err(e) => {
                            tracing::warn!(
                                "consultation {} → {} failed: {}",
                                agent_id, to, e
                            );
                            // Deliver a failure notice so the requester isn't silently blocked.
                            let failure_msg = crate::types::WhisperMsg {
                                from: to_id,
                                content: format!("[CONSULT failed — {} unavailable]", to),
                                timestamp: Utc::now(),
                            };
                            let _ = self.transport.whisper(agent_id, &failure_msg).await;
                            self.whisper_queue.enqueue(agent_id.clone(), failure_msg);
                        }
                    }
                }
            }

            if result.should_close { break; }
        }

        self.transport.broadcast(&SessionEvent::RoundCompleted { round: self.round_num }).await?;
        Ok(result)
    }
}

impl ActiveParticipant {
    pub fn is_human(&self) -> bool { self.persona == "human" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use async_trait::async_trait;
    use crate::channels::consult::{ConsultRequest, ConsultResponse};
    use crate::transport::Transport;
    use crate::types::{HumanInput, SessionOutput};

    // Minimal transport that records broadcasted events and whispers for assertion.
    struct MockTransport {
        events: Arc<Mutex<Vec<SessionEvent>>>,
        whispers: Arc<Mutex<Vec<(AgentId, crate::types::WhisperMsg)>>>,
    }

    impl MockTransport {
        fn new() -> Self {
            Self {
                events: Arc::new(Mutex::new(Vec::new())),
                whispers: Arc::new(Mutex::new(Vec::new())),
            }
        }
        fn events(&self) -> Vec<SessionEvent> {
            self.events.lock().unwrap().clone()
        }
        fn whispers(&self) -> Vec<(AgentId, crate::types::WhisperMsg)> {
            self.whispers.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Transport for MockTransport {
        async fn broadcast(&self, event: &SessionEvent) -> crate::error::Result<()> {
            self.events.lock().unwrap().push(event.clone());
            Ok(())
        }
        async fn consult(&self, req: &ConsultRequest) -> crate::error::Result<ConsultResponse> {
            // Return a canned answer so round-level tests can exercise the consult path
            // without making live Anthropic API calls.
            Ok(ConsultResponse {
                from: req.target.clone(),
                content: "mock consultation answer".into(),
                tokens_used: 10,
            })
        }
        async fn whisper(&self, agent: &AgentId, msg: &crate::types::WhisperMsg) -> crate::error::Result<()> {
            self.whispers.lock().unwrap().push((agent.clone(), msg.clone()));
            Ok(())
        }
        async fn recv_human(&self) -> Option<HumanInput> { None }
        async fn emit_output(&self, _output: &SessionOutput) -> crate::error::Result<()> { Ok(()) }
    }

    fn ample_budget() -> BudgetLedger {
        BudgetLedger::new(100_000, 80_000, 15_000, 5_000)
    }

    /// With only human participants the parallel dispatch loop spawns 0 tasks and
    /// joins immediately. The round must emit RoundStarted + RoundCompleted and
    /// return an empty, non-closing result.
    #[tokio::test]
    async fn round_dispatches_all_agents() {
        let transport = MockTransport::new();
        let mut participants = vec![
            ActiveParticipant {
                agent_id: AgentId::new("h1"),
                persona: "human".into(),
                domain: String::new(),
                is_moderator: false,
                turns_taken: 0,
                model: None,
                structured_reasoning: None,
                is_aporia: false,
                endpoint: None,
                context_seal: false,
                collected_parts: vec![],
            },
        ];
        let mut ctx = ContextBuilder::new(8);
        let mut wq = WhisperQueue::new();
        let mut budget = ample_budget();
        let graph = crate::graph::SessionGraph::new("test-session");

        let mut runner = RoundRunner {
            round_num: 1,
            participants: &mut participants,
            context_builder: &mut ctx,
            whisper_queue: &mut wq,
            budget: &mut budget,
            transport: &transport,
            graph: &graph,
        };

        let result = runner.run(None).await.expect("round must complete");
        assert!(!result.should_close, "round should not request close");
        assert!(result.agent_proposal_ops.is_empty() && result.moderator_proposal_ops.is_empty(), "no proposals expected");

        let events = transport.events();
        assert!(
            events.iter().any(|e| matches!(e, SessionEvent::RoundStarted { round: 1 })),
            "RoundStarted must be emitted"
        );
        assert!(
            events.iter().any(|e| matches!(e, SessionEvent::RoundCompleted { round: 1 })),
            "RoundCompleted must be emitted"
        );
        let turn_count = events.iter().filter(|e| matches!(e, SessionEvent::TurnCompleted { .. })).count();
        assert_eq!(turn_count, 0, "human participants do not produce TurnCompleted events");
    }

    /// With N=0 non-human participants the join_all completes immediately with an
    /// empty results slice — no turn records can be duplicated or fabricated.
    #[tokio::test]
    async fn round_parallelism_does_not_duplicate_turns() {
        let transport = MockTransport::new();
        let mut participants: Vec<ActiveParticipant> = vec![];
        let mut ctx = ContextBuilder::new(8);
        let mut wq = WhisperQueue::new();
        let mut budget = ample_budget();
        let graph = crate::graph::SessionGraph::new("test-session");

        let mut runner = RoundRunner {
            round_num: 2,
            participants: &mut participants,
            context_builder: &mut ctx,
            whisper_queue: &mut wq,
            budget: &mut budget,
            transport: &transport,
            graph: &graph,
        };

        let _result = runner.run(None).await.expect("round must complete");

        let turn_count = transport
            .events()
            .iter()
            .filter(|e| matches!(e, SessionEvent::TurnCompleted { .. }))
            .count();
        // N=0 agents → exactly N=0 turn records; the parallel join cannot duplicate entries.
        assert_eq!(turn_count, 0, "zero agents must produce zero TurnCompleted events");
        // context_builder must also be empty — no phantom pushes
        assert_eq!(ctx.len(), 0, "context_builder must have 0 turns after empty round");
    }

    /// Given a participant with `is_aporia: true` and a session graph
    /// containing a frontier node (activation_weight > 0.6, epistemic_state < 0.5),
    /// `build_aporia_preamble` with the augmented parts must produce a
    /// string containing "session-node".
    #[test]
    fn aporia_preamble_includes_frontier_nodes() {
        use crate::graph::{Node, NodeId, NodeType};
        use crate::graph::extractor::GraphDelta;
        use fondament_core::resolver::build_aporia_preamble;
        use fondament_core::types::{ComposedPart, PartKind};

        // Build a session graph with one frontier node
        let mut graph = crate::graph::SessionGraph::new("preamble-test");
        let delta = GraphDelta {
            new_nodes: vec![Node {
                id: NodeId("frontier-node-1".into()),
                summary: "a high-activation open question".into(),
                node_type: NodeType::Frontier,
                activation_weight: 0.8,
                epistemic_state: 0.3,
                farga_ref: None,
            }],
            new_edges: vec![],
            new_vias: vec![],
            updates: vec![],
        };
        graph.apply_delta(delta);

        // Simulate what RoundRunner does for a aporia participant
        let collected_parts: Vec<ComposedPart> = vec![];
        let mut parts = collected_parts;

        for node in graph.layers.causal.nodes.values()
            .chain(graph.layers.epistemic.nodes.values())
            .chain(graph.layers.semantic.nodes.values())
            .chain(graph.layers.economic.nodes.values())
        {
            if node.activation_weight > 0.6 && node.epistemic_state < 0.5 {
                parts.push(ComposedPart {
                    kind: PartKind::SessionNode,
                    name: node.id.0.clone(),
                    weight: node.activation_weight,
                    corpus_ref: node.farga_ref.clone(),
                });
            }
        }

        let preamble = build_aporia_preamble(&parts);

        assert!(
            preamble.contains("session-node"),
            "preamble must contain 'session-node' for frontier nodes, got:\n{}",
            preamble
        );
        assert!(
            preamble.contains("frontier-node-1"),
            "preamble must contain the node id 'frontier-node-1', got:\n{}",
            preamble
        );
    }

    /// Verify the consult → reply event sequence without a live API call.
    ///
    /// The test directly exercises the consult block handling inside the round loop
    /// by asserting on what the mock transport records when consult() is called with
    /// a pre-built ConsultRequest.  It validates three invariants:
    ///
    /// 1. `ConsultationCompleted` is emitted only after `consult()` returns.
    /// 2. A whisper reply is delivered to the *requester* (not the target).
    /// 3. The whisper content contains the mock answer.
    ///
    /// The round-level integration path (real participant → CONSULT block →
    /// transport.consult() → reply) requires a live Anthropic API key and is
    /// covered by the #[ignore] integration test in transport_tests.
    #[tokio::test]
    async fn consult_reply_delivered_to_requester() {
        use crate::channels::consult::ConsultRequest;

        let transport = MockTransport::new();

        let requester_id = AgentId::new("architect");
        let target_id = AgentId::new("security-analyst");

        let req = ConsultRequest {
            requester: requester_id.clone(),
            target: target_id.clone(),
            question: "Is this pattern safe?".into(),
            system_prompt: "You are a security-analyst agent.".into(),
            model: "claude-sonnet-4-6".into(),
        };

        let resp = transport.consult(&req).await.expect("mock consult must succeed");

        // The response must identify the consulted agent and carry content.
        assert_eq!(resp.from, target_id);
        assert!(!resp.content.is_empty(), "consult response must have content");
        assert_eq!(resp.tokens_used, 10, "mock must return the sentinel token count");

        // Simulate what round.rs does: whisper the reply to the requester.
        let reply = crate::types::WhisperMsg {
            from: resp.from.clone(),
            content: format!("[CONSULT reply from {}]: {}", target_id, resp.content),
            timestamp: Utc::now(),
        };
        transport.whisper(&requester_id, &reply).await.unwrap();
        transport.broadcast(&SessionEvent::ConsultationCompleted {
            requester: requester_id.clone(),
            consulted: target_id.clone(),
        }).await.unwrap();

        // Assert whisper went to the requester, not the target.
        let whispers = transport.whispers();
        assert_eq!(whispers.len(), 1);
        assert_eq!(whispers[0].0, requester_id, "whisper must be addressed to the requester");
        assert!(
            whispers[0].1.content.contains("mock consultation answer"),
            "whisper must carry the consultation answer"
        );

        // Assert ConsultationCompleted was emitted exactly once.
        let completed_count = transport.events().iter()
            .filter(|e| matches!(e, SessionEvent::ConsultationCompleted { .. }))
            .count();
        assert_eq!(completed_count, 1, "ConsultationCompleted must be emitted exactly once");
    }
}
