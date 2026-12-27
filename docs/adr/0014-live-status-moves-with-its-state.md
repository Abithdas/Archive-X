# 0014. Live status (`/ws`) moves with the state it reports; no event bus

**Status:** accepted; done for the jobs (migration plan D11).

**Context.** The first plan had an event bus in Phase 1: Python would publish events, `ax-server` would carry them to the pages. Checked in Phase 1, `/ws` is not an event stream. It sends a snapshot of job and transfer status, built on a timer from Python's in-memory state (`web/routes_settings.py`, `steady_status_json`). A bus fed by Python would only copy that state across the process boundary, and would need its own ordering and replay rules.

**Decision.**
- No event bus between the two backends.
- `/ws` is answered by whichever side owns the state it reports. While the front door runs the job manager (Phase 3, on by default), it answers `/ws` itself (`crates/ax-server/src/jobs_ws.rs`), from the same status it answers `/api/status` with, cached 0.25 s and shared by both.
- The transfer part of the status still comes from the backend, in the same call, until the transfers move (Phase 4).
- The messages keep Python's form and timing: a message when the status changes beyond its age fields, or every 10 s; close codes 4401 (signed out), 1011 (status unavailable) and 1012 (the manager stopped).

**Consequences.** The pages need no change. When Phase 4 moves the transfers, their part of the snapshot moves into the same status and the backend call goes away.
