pub mod agents; // AG-16 (#51): HTTP run API — submit/events/cancel/HITL over /v1/agents/run
pub mod analytics; // O2: analytics read model (/v1/analytics/*) — spend/plane-split/overview/…
pub mod ask; // C1/C4: grounded Ask — RAG generation with citations (/v1/spaces, /v1/spaces/:id/ask)
pub mod chat;
pub mod config; // D4: versioned config snapshot spine (/v1/config/snapshot) + bump
pub mod documents; // C5: RAG document HTTP surface (/v1/documents/*)
pub mod health;
pub mod judge; // C6: synchronous quality-judge scoring (/v1/judge) — desktop Compare
pub mod ledger; // O1: capability-gated ledger reads (/v1/audit, /v1/requests)
pub mod mcp; // X1: MCP tool runtime wiring (/rpc/mcp/*) + chat-loop collaborators
pub mod retrieve; // C5: RAG hybrid retrieval (/v1/spaces/:id/retrieve)
pub mod rpc; // C1: gateway-mediated privileged writes (/rpc/*)
pub mod status;
pub mod whoami;
