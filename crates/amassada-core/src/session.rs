use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;
use crate::blocks::ProposalOp;
use crate::budget::BudgetLedger;
use crate::canvas::Canvas;
use crate::channels::whisper::WhisperQueue;
use crate::context::ContextBuilder;
use crate::error::Result;
use crate::farga;
use crate::graph::{extract_delta, select_scope_from_response, GraphDelta, NodeId, NodeType, NodeUpdate, SessionGraph};
use crate::round::RoundRunner;
use crate::synthesis::synthesize_artifacts;
use crate::transport::Transport;
use crate::types::{ActiveParticipant, AgentId, SessionEvent, SessionOutput};

pub struct SessionEngine {
    pub session_id: String,
    pub canvas: Canvas,
    pub goal: String,
    pub graph: SessionGraph,
    transport: Arc<dyn Transport>,
    canvas_library: HashMap<String, Canvas>,
    farga_base_url: Option<String>,
    /// Path to the Fondament repo root. When set, participant domain strings are
    /// resolved via fondament::resolve_persona before building system prompts.
    fondament_path: Option<String>,
}

impl SessionEngine {
    /// Create a new session with a fresh `SessionGraph`.
    /// If `farga_base_url` is `Some`, the graph is persisted to Farga at
    /// session end.
    pub fn new(canvas: Canvas, goal: String, transport: Arc<dyn Transport>) -> Self {
        let session_id = Uuid::new_v4().to_string();
        let graph = SessionGraph::new(&session_id);
        Self {
            session_id,
            canvas,
            goal,
            graph,
            transport,
            canvas_library: HashMap::new(),
            farga_base_url: None,
            fondament_path: None,
        }
    }

    pub fn with_fondament(mut self, path: impl Into<String>) -> Self {
        self.fondament_path = Some(path.into());
        self
    }

    /// Attach a Farga base URL.  When set, the graph is loaded at session
    /// start (if a prior run exists) and saved at session end.  Call before
    /// `run()`.
    pub fn with_farga(mut self, base_url: impl Into<String>) -> Self {
        self.farga_base_url = Some(base_url.into());
        self
    }

    /// Load an existing session from Farga (for continuing sessions).
    ///
    /// If Farga is unreachable or the session has no prior graph, falls back
    /// to a fresh `SessionGraph`.  Always non-fatal.
    pub async fn load(
        session_id: impl Into<String>,
        canvas: Canvas,
        goal: String,
        transport: Arc<dyn Transport>,
        farga_base_url: impl Into<String>,
    ) -> Self {
        let session_id = session_id.into();
        let farga_base_url = farga_base_url.into();
        let graph = farga::load_graph(&farga_base_url, &session_id)
            .await
            .unwrap_or_else(|| {
                tracing::warn!(
                    "farga: no graph found for session {}, starting fresh",
                    session_id
                );
                SessionGraph::new(&session_id)
            });

        Self {
            session_id,
            canvas,
            goal,
            graph,
            transport,
            canvas_library: HashMap::new(),
            farga_base_url: Some(farga_base_url),
            fondament_path: None,
        }
    }

    pub fn with_canvas_library(mut self, library: HashMap<String, Canvas>) -> Self {
        self.canvas_library = library;
        self
    }

    /// Resolve a participant's domain string to actual Fondament context + composition parts.
    /// Falls back to the raw domain string when fondament_path is unset or resolution fails.
    fn resolve_participant_domain(&self, domain: &str)
        -> (String, Vec<fondament_core::types::ComposedPart>)
    {
        if let Some(ref fp) = self.fondament_path {
            match crate::fondament::resolve_persona(fp, domain) {
                Ok(resolved) => return (resolved.context, resolved.collected_parts),
                // A `fondament/...` domain is an explicit persona reference: failing to
                // resolve it means the seat runs with no real persona (see #42), so make
                // it visible. Free-text domains legitimately fall through at debug level.
                Err(e) if domain.starts_with("fondament/") => tracing::warn!(
                    "fondament persona '{}' not resolved ({}); seat falls back to the raw string",
                    domain, e
                ),
                Err(e) => tracing::debug!("domain '{}' is not a fondament persona ({}), using raw string", domain, e),
            }
        }
        (domain.to_string(), vec![])
    }

    pub async fn run(&mut self) -> Result<SessionOutput> {
        // Use a local mutable canvas so hot-switch mid-session is possible
        let mut active_canvas = self.canvas.clone();

        // SSRF guard: fail the session before any event/network activity.
        if let Err(e) = active_canvas.validate_endpoints() {
            let _ = self.transport.broadcast(&SessionEvent::SessionFailed {
                reason: e.to_string(),
            }).await;
            return Err(e);
        }

        self.transport.broadcast(&SessionEvent::SessionStarted {
            canvas_id: active_canvas.id.clone(),
            goal: self.goal.clone(),
        }).await?;

        // Assemble participants from canvas definitions, resolving Fondament domain context
        // when fondament_path is set so inline (non-endpoint) participants get real personas.
        let mut participants: Vec<ActiveParticipant> = active_canvas.initial_participants.iter()
            .enumerate()
            .map(|(i, def)| {
                let (domain, collected_parts) = self.resolve_participant_domain(&def.domain);
                ActiveParticipant {
                    agent_id: AgentId::new(&format!("{}-{}", def.persona, i)),
                    persona: def.persona.clone(),
                    domain,
                    turns_taken: 0,
                    is_moderator: def.is_moderator(),
                    model: def.model.clone(),
                    structured_reasoning: def.to_structured_reasoning(),
                    is_aporia: def.is_aporia(),
                    endpoint: def.endpoint.clone(),
                    context_seal: def.is_sealed(),
                    collected_parts,
                }
            })
            .collect();

        let mut budget = BudgetLedger::new(
            active_canvas.budget.total_tokens,
            active_canvas.budget.pools.main_session,
            active_canvas.budget.pools.consultations,
            active_canvas.budget.pools.mod_whisper,
        );

        let mut context_builder = ContextBuilder::new(active_canvas.rounds.context_window);
        let mut whisper_queue = WhisperQueue::new();

        let mut current_round = 1u32;
        // Trajectory-conditioned scope for the round about to run, carried
        // forward from the PREVIOUS round's response (see
        // docs/superpowers/specs/2026-07-01-trajectory-conditioned-collapse.md,
        // "f(response) -> next_scope" -- the piece that spec named as not yet
        // built). `None` on round 1 (nothing produced yet) and whenever
        // selection fails or returns empty, falling back to the static
        // Frontier-flag selection below.
        let mut next_scope_ids: Option<Vec<NodeId>> = None;

        while current_round <= active_canvas.rounds.max {
            // Skip shared_context only when the graph is genuinely empty (new
            // session, graph.version == 0).  For resumed sessions graph.version > 0
            // on entry, so round 1 of a resumed session must still receive the
            // existing graph content.  Also guard against an empty frontier set —
            // retrieve(&[], 1) returns a sparse header-only blob that wastes a
            // cache slot without providing useful context.
            let shared_context = if current_round == 1 && self.graph.version == 0 {
                None
            } else {
                // Prefer the trajectory-conditioned scope selected from the
                // previous round's response; fall back to the static
                // Frontier-flag selection on round 1 or when the previous
                // round's selection came back empty/failed.
                let scope_ids: Vec<NodeId> = match &next_scope_ids {
                    Some(ids) if !ids.is_empty() => ids.clone(),
                    _ => self.graph.layers.causal.nodes.values()
                        .filter(|n| n.node_type == NodeType::Frontier)
                        .map(|n| n.id.clone())
                        .collect(),
                };
                if scope_ids.is_empty() {
                    None
                } else {
                    Some(self.graph.retrieve(&scope_ids, 1))
                }
            };

            let mut runner = RoundRunner {
                round_num: current_round,
                participants: &mut participants,
                context_builder: &mut context_builder,
                whisper_queue: &mut whisper_queue,
                budget: &mut budget,
                transport: &*self.transport,
                graph: &self.graph,
            };

            let result = runner.run(shared_context).await?;

            // ── Round-boundary graph update ───────────────────────────────────

            // 1. Apply proposals: agent proposals first, then moderator proposals.
            //    Because apply_delta is last-write-wins, applying moderator last
            //    gives moderator precedence on any conflicting node/edge update.
            self.graph.apply_delta(proposals_to_delta(result.agent_proposal_ops));
            self.graph.apply_delta(proposals_to_delta(result.moderator_proposal_ops));

            // 2. Extract additional delta from transcript via Haiku (non-fatal).
            if !result.round_transcript.is_empty() {
                let existing_node_ids: Vec<NodeId> = self.graph.layers.causal.nodes.keys()
                    .chain(self.graph.layers.epistemic.nodes.keys())
                    .chain(self.graph.layers.semantic.nodes.keys())
                    .chain(self.graph.layers.economic.nodes.keys())
                    .cloned()
                    .collect();

                match extract_delta(&result.round_transcript, &existing_node_ids, None).await {
                    Ok(extraction_delta) => {
                        self.graph.apply_delta(extraction_delta);
                    }
                    Err(e) => {
                        tracing::warn!("graph extraction failed (non-fatal): {}", e);
                    }
                }

                // 3. Trajectory-conditioned scope selection for the NEXT round:
                //    f(response) -> next_scope, using the round's own response
                //    (its transcript) against the graph as it stands after the
                //    extraction above. Non-fatal — a failure or empty result
                //    just means next round falls back to the static
                //    Frontier-flag selection.
                let causal_nodes: Vec<_> = self.graph.layers.causal.nodes.values().cloned().collect();
                match select_scope_from_response(&result.round_transcript, &causal_nodes, None).await {
                    Ok(ids) => {
                        next_scope_ids = Some(ids);
                    }
                    Err(e) => {
                        tracing::warn!("trajectory-conditioned scope selection failed (non-fatal, falling back to Frontier-flag selection): {}", e);
                        next_scope_ids = None;
                    }
                }
            } else {
                next_scope_ids = None;
            }

            // ─────────────────────────────────────────────────────────────────

            // Apply canvas hot-switch if requested
            if let Some(new_canvas_id) = result.canvas_switch {
                if let Some(new_canvas) = self.canvas_library.get(&new_canvas_id) {
                    if let Err(e) = new_canvas.validate_endpoints() {
                        let _ = self.transport.broadcast(&SessionEvent::SessionFailed {
                            reason: e.to_string(),
                        }).await;
                        return Err(e);
                    }
                    active_canvas = new_canvas.clone();
                    // Re-initialize participants from new canvas with domain resolution
                    participants = active_canvas.initial_participants.iter()
                        .enumerate()
                        .map(|(i, def)| {
                            let (domain, collected_parts) = self.resolve_participant_domain(&def.domain);
                            ActiveParticipant {
                                agent_id: AgentId::new(&format!("{}-{}", def.persona, i)),
                                persona: def.persona.clone(),
                                domain,
                                turns_taken: 0,
                                is_moderator: def.is_moderator(),
                                model: def.model.clone(),
                                structured_reasoning: def.to_structured_reasoning(),
                                is_aporia: def.is_aporia(),
                                endpoint: def.endpoint.clone(),
                                context_seal: def.is_sealed(),
                                collected_parts,
                            }
                        })
                        .collect();
                } else {
                    tracing::warn!("SWITCH_CANVAS: canvas '{}' not found in library", new_canvas_id);
                }
            }

            if let Some(reason) = result.approval_requested {
                // Wait for human input (simplified — polling)
                loop {
                    if let Some(input) = self.transport.recv_human().await {
                        match input.kind {
                            crate::types::HumanInputKind::Approve => break,
                            crate::types::HumanInputKind::Reject => {
                                // Re-notify the moderator in the next round: previously a
                                // rejection resumed the session indistinguishably from an
                                // approval, so the moderator never learned it was refused.
                                if let Some(m) = participants.iter().find(|p| p.is_moderator) {
                                    let msg = crate::types::WhisperMsg {
                                        from: AgentId::new("human"),
                                        content: format!(
                                            "[APPROVAL REJECTED] The human rejected your approval request ({}). {}",
                                            reason, input.content
                                        ),
                                        timestamp: chrono::Utc::now(),
                                    };
                                    let _ = self.transport.whisper(&m.agent_id, &msg).await;
                                    whisper_queue.enqueue(m.agent_id.clone(), msg);
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
            }

            if close_ends_session(
                result.should_close,
                result.forced_close,
                current_round,
                active_canvas.rounds.min,
            ) {
                break;
            }
            if result.should_close {
                tracing::info!(
                    "moderator CLOSE ignored in round {} (< rounds.min {})",
                    current_round, active_canvas.rounds.min
                );
                // Tell the moderator, otherwise it cannot know its CLOSE was a no-op.
                if let Some(m) = participants.iter().find(|p| p.is_moderator) {
                    let msg = crate::types::WhisperMsg {
                        from: AgentId::new("engine"),
                        content: format!(
                            "[CLOSE ignored] Round {} is below this canvas's minimum of {} rounds; the session continues. Close again once round {} is reached.",
                            current_round, active_canvas.rounds.min, active_canvas.rounds.min
                        ),
                        timestamp: chrono::Utc::now(),
                    };
                    let _ = self.transport.whisper(&m.agent_id, &msg).await;
                    whisper_queue.enqueue(m.agent_id.clone(), msg);
                }
            }

            current_round += 1;
        }

        // Synthesis phase
        self.transport.broadcast(&SessionEvent::SynthesisStarted).await?;

        let artifacts = synthesize_artifacts(
            &active_canvas.output.sections,
            &context_builder,
            &active_canvas.id,
            &self.goal,
        ).await?;

        for art in &artifacts {
            self.transport.broadcast(&SessionEvent::ArtifactCompleted {
                id: art.id.clone(),
                title: art.title.clone(),
            }).await?;
        }

        self.transport.broadcast(&SessionEvent::SessionCompleted).await?;

        let output = SessionOutput {
            session_id: self.session_id.clone(),
            canvas_id: active_canvas.id.clone(),
            goal: self.goal.clone(),
            artifacts,
            total_tokens: budget.total_consumed(),
        };

        self.transport.emit_output(&output).await?;

        // ── Farga persistence ─────────────────────────────────────────────────
        // Non-fatal: errors are logged inside save_graph; session output is
        // returned regardless.
        if let Some(ref base_url) = self.farga_base_url {
            farga::save_graph(base_url, &self.session_id, &self.graph).await;
        }

        Ok(output)
    }
}

/// Whether the round that just finished ends the session.
///
/// A moderator CLOSE only takes effect once `current_round >= rounds.min`
/// (a canvas's `min` is "session cannot close before this round"). A forced
/// close (budget exhaustion) always ends the session.
pub(crate) fn close_ends_session(
    moderator_close: bool,
    forced_close: bool,
    current_round: u32,
    min_rounds: u32,
) -> bool {
    forced_close || (moderator_close && current_round >= min_rounds)
}

// ── Graph helpers ─────────────────────────────────────────────────────────────

/// Convert agent-proposed ops into a `GraphDelta` without any API call.
/// Pure conversion: NewNode → new_nodes, NewEdge → new_edges, etc.
fn proposals_to_delta(ops: Vec<ProposalOp>) -> GraphDelta {
    let mut new_nodes = Vec::new();
    let mut new_edges = Vec::new();
    let mut new_vias  = Vec::new();
    let mut updates   = Vec::new();

    for op in ops {
        match op {
            ProposalOp::NewNode { node }                                => new_nodes.push(node),
            ProposalOp::NewEdge { edge }                                => new_edges.push(edge),
            ProposalOp::NewVia  { via }                                 => new_vias.push(via),
            ProposalOp::UpdateNode { id, activation_weight, epistemic_state } => {
                updates.push(NodeUpdate { id, activation_weight, epistemic_state });
            }
        }
    }

    GraphDelta { new_nodes, new_edges, new_vias, updates }
}

#[cfg(test)]
mod close_gate_tests {
    use super::close_ends_session;

    #[test]
    fn close_before_min_is_ignored() {
        assert!(!close_ends_session(true, false, 1, 3));
        assert!(!close_ends_session(true, false, 2, 3));
    }

    #[test]
    fn close_at_or_after_min_ends_session() {
        assert!(close_ends_session(true, false, 3, 3));
        assert!(close_ends_session(true, false, 5, 3));
    }

    #[test]
    fn no_close_never_ends_session() {
        assert!(!close_ends_session(false, false, 9, 3));
    }

    #[test]
    fn min_zero_or_one_keeps_previous_behaviour() {
        // Canvases with min <= 1 close on the first moderator CLOSE, as before.
        assert!(close_ends_session(true, false, 1, 0));
        assert!(close_ends_session(true, false, 1, 1));
    }

    #[test]
    fn forced_close_overrides_min() {
        assert!(close_ends_session(false, true, 1, 5));
        assert!(close_ends_session(true, true, 1, 5));
    }
}
