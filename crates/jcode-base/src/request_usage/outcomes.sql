BEGIN IMMEDIATE;
CREATE INDEX IF NOT EXISTS unknown_attempts_session ON unknown_attempts(session_id);
CREATE TABLE IF NOT EXISTS worker_runs (
    session_id TEXT PRIMARY KEY, coordinator_session_id TEXT NOT NULL,
    model TEXT NOT NULL, effort TEXT, profile TEXT, isolation TEXT NOT NULL,
    spawned_at TEXT NOT NULL, daemon_socket TEXT NOT NULL, daemon_pid INTEGER NOT NULL,
    ended_at TEXT, terminal_state TEXT CHECK (terminal_state IN
        ('completed','failed','stopped','timed_out','budget_exhausted')),
    verdict TEXT CHECK (verdict IN ('PASS','ISSUES','BLOCKED')),
    tool_calls INTEGER NOT NULL DEFAULT 0, tool_errors INTEGER NOT NULL DEFAULT 0,
    CHECK ((ended_at IS NULL) = (terminal_state IS NULL))
);
CREATE INDEX IF NOT EXISTS worker_runs_open ON worker_runs(daemon_socket, daemon_pid)
    WHERE ended_at IS NULL;
CREATE INDEX IF NOT EXISTS worker_runs_ended ON worker_runs(ended_at);
CREATE TABLE IF NOT EXISTS request_context (
    request_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, at TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('root','worker')), profile TEXT,
    unsent INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS request_context_session ON request_context(session_id, at);
CREATE TABLE IF NOT EXISTS session_first_prefix (
    session_id TEXT PRIMARY KEY, request_id TEXT NOT NULL REFERENCES request_context(request_id),
    system_bytes INTEGER NOT NULL, tool_definition_bytes INTEGER NOT NULL,
    eager_tool_count INTEGER NOT NULL, deferred_tool_count INTEGER NOT NULL
);
CREATE VIEW IF NOT EXISTS worker_outcomes AS
SELECT w.session_id, w.coordinator_session_id, w.model, w.effort, w.profile, w.isolation,
       w.spawned_at, w.ended_at, w.terminal_state, w.verdict,
       COUNT(c.request_id) AS provider_requests, w.tool_calls, w.tool_errors,
       COALESCE(SUM(r.cached_input + r.uncached_input), 0) AS input_tokens,
       COALESCE(SUM(r.cached_input), 0) AS cached_input_tokens,
       COALESCE(SUM(r.output), 0) AS output_tokens,
       COUNT(r.request_id) AS requests_with_usage,
       SUM(CASE WHEN s.estimated_cost = 0 THEN s.cost_micros END) AS metered_cost_micros,
       SUM(CASE WHEN s.estimated_cost = 1 THEN s.cost_micros END) AS api_equivalent_cost_micros,
       COUNT(s.cost_micros) AS priced_requests
FROM worker_runs w
LEFT JOIN request_context c ON c.session_id = w.session_id
    AND c.at BETWEEN w.spawned_at AND w.ended_at AND c.unsent = 0
LEFT JOIN requests r ON r.request_id = c.request_id AND r.session_id = c.session_id
LEFT JOIN request_stats s ON s.request_id = r.request_id
WHERE w.ended_at IS NOT NULL
GROUP BY w.session_id;
COMMIT;
