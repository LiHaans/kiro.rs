# High-Concurrency Investigation Report

## Scope
This report reviews the public Anthropic-compatible API path and its upstream Kiro integration, focusing on slow responses, 429 errors, and account bans under high concurrent load. The findings are based on static code analysis of the server, provider, token manager, and token counting path.

## Observed Behavior
- Under high concurrency, requests appear to concentrate on a single account, causing 429 rate limits.
- An account that is used continuously for ~20 minutes becomes banned/blocked upstream.

## Key Findings (Most Likely Impact)
1) Credential selection is sticky and does not rotate on 429, so all traffic can stay on one account.
   - Evidence: `MultiTokenManager::acquire_context` uses `current_id` and only changes on failures/disable; `KiroProvider` treats 429 as transient and does not call `report_failure`, so no automatic switch occurs (`src/kiro/token_manager.rs`, `src/kiro/provider.rs`).
   - Impact: a single account handles all concurrent requests, quickly hitting 429 and then the continuous-use ban window.

2) No per-credential concurrency or cooldown controls exist.
   - Evidence: credential entries track only `failure_count` and `disabled` state, with no in-flight counters or cooldown timers (`src/kiro/token_manager.rs`).
   - Impact: a single account can be flooded with concurrent calls or used continuously without enforced rest, increasing 429s and ban risk.

3) Upstream HTTP requests force `Connection: close`, disabling keep-alive and connection reuse.
   - Evidence: `src/kiro/provider.rs` sets `Connection: close` in both `build_headers` and `build_mcp_headers`.
   - Impact: every request creates a new TCP/TLS connection. Under high concurrency, this increases latency, CPU, and TIME_WAIT usage, and can trigger socket exhaustion or transient upstream errors.

4) Token counting does a blocking call per request and creates a new HTTP client each time.
   - Evidence: `src/token.rs` uses `tokio::task::block_in_place` + `Handle::block_on(call_remote_count_tokens(...))` inside `count_all_tokens`, and `call_remote_count_tokens` builds a new `reqwest::Client` per call.
   - Impact: blocking in async handlers starves Tokio worker threads and amplifies latency under load. Per-request client creation adds unnecessary TLS handshakes and heap churn.

5) Token refresh is globally serialized and can block many concurrent requests.
   - Evidence: `src/kiro/token_manager.rs` uses a single `refresh_lock: TokioMutex<()>` for all credentials in `try_ensure_token`.
   - Impact: when tokens are near expiry or invalid, all concurrent requests queue behind a single refresh, creating latency spikes and timeouts.

6) Outbound HTTP client pool is not tuned and uses a very long global timeout.
   - Evidence: `src/http_client.rs` only sets `.timeout(Duration::from_secs(timeout_secs))` (12 minutes for Kiro calls), no `connect_timeout`, `pool_max_idle_per_host`, or `tcp_keepalive`.
   - Impact: slow or stuck connections tie up resources longer than needed. Under burst load, the pool behavior is unpredictable, especially combined with forced connection close.

7) High-frequency logging on every request can become a bottleneck.
   - Evidence: `src/anthropic/handlers.rs` logs at `INFO` for each request and for some streaming events.
   - Impact: synchronous log I/O can add measurable latency when QPS is high.

## Secondary Risks
- Retry behavior can amplify load during upstream instability.
  - Evidence: `src/kiro/provider.rs` retries up to `min(total_credentials * 3, 9)` attempts with short backoff; each attempt opens a new connection due to `Connection: close`.
  - Impact: under high traffic, retry storms can cause cascading failure.

- Event stream decoding buffers are per-connection (up to 16MB), and long-lived streams multiply memory usage.
  - Evidence: `src/kiro/parser/decoder.rs` default `DEFAULT_MAX_BUFFER_SIZE = 16 * 1024 * 1024`.
  - Impact: many concurrent streaming requests can increase memory pressure.

## Recommendations (Prioritized)
1) Implement load balancing across credentials with concurrency caps.
   - Select a credential by least-in-flight (or weighted round-robin) instead of `current_id` stickiness.
   - Add a per-credential in-flight limit to prevent a single account from being saturated.
   - Files: `src/kiro/token_manager.rs`, `src/kiro/provider.rs`.

2) Add 429 cooldowns and continuous-use rotation.
   - On 429, mark the credential as cooling down for N seconds and switch immediately.
   - Track continuous usage time; after ~15-18 minutes of sustained usage, rotate and cool down that credential for 5-10 minutes (with jitter).
   - This directly targets the 20-minute ban behavior while keeping overall usage high.

3) Introduce per-credential rate limiting (token bucket).
   - Concurrency alone does not cap QPS; add a light QPS limiter per credential to avoid bursts that trigger 429.
   - Consider separate limits for streaming vs non-streaming requests.

4) Add backpressure when all credentials are cooling down or saturated.
   - Return 429/503 with a short `Retry-After` instead of queuing unbounded requests.
   - This protects upstream and prevents account bans.

5) Remove `Connection: close` from Kiro/MCP requests and enable keep-alive.
   - Files: `src/kiro/provider.rs`.
   - Expected impact: immediate latency reduction and fewer connection errors under load.

6) Make token counting fully async and reuse a shared HTTP client.
   - Replace `block_in_place + Handle::block_on` with an async path from handlers.
   - Introduce a global/shared `reqwest::Client` for count_tokens calls.
   - Files: `src/token.rs`, `src/anthropic/handlers.rs`.

7) Add upstream client tuning and sane timeouts.
   - Use `connect_timeout`, `pool_idle_timeout`, `pool_max_idle_per_host`, `tcp_keepalive`.
   - Consider a shorter request timeout for non-streaming calls, and a separate client for streaming.
   - File: `src/http_client.rs`.

8) Reduce contention in token refresh.
   - Use per-credential refresh locks or a refresh-on-background schedule.
   - Cache tokens with early-refresh thresholds and a jitter window.
   - File: `src/kiro/token_manager.rs`.

9) Adjust logging level or sampling for hot paths.
   - Reduce request-level logs from INFO to DEBUG or implement sampling.
   - Files: `src/anthropic/handlers.rs`, `src/anthropic/stream.rs`.

## Suggested Validation Plan
- Load test: `wrk` / `k6` with mixed streaming and non-streaming requests; compare p95/p99 latency and error rate before/after.
- Distribution check: verify per-credential request share (no single account dominates).
- 429/ban monitoring: track 429 counts and cooldown activations; confirm bans drop to near-zero.
- Connection churn: monitor `ss -s`, `netstat`, and TIME_WAIT counts to confirm keep-alive is working.
- Runtime saturation: track Tokio worker utilization and blocking time.
- Upstream timing: instrument request/response latency and retry counts in `KiroProvider`.

## Quick Reference (Code Locations)
- Upstream headers: `src/kiro/provider.rs`
- HTTP client builder: `src/http_client.rs`
- Token counting: `src/token.rs`
- Token manager refresh lock: `src/kiro/token_manager.rs`
- Request handlers: `src/anthropic/handlers.rs`
