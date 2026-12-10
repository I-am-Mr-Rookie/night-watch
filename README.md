# Night Watch

Night Watch is an event-processing API for fraud decisions. It processes each
session's event stream, tracks account state and holds, and applies rules to
approve, hold, or decline money events.

- Live: [api.rookiecoders.tech](https://api.rookiecoders.tech)
- Fallback: [Railway service URL](https://night-watch-production-87a864ee.up.railway.app)
- Stack: Rust, axum, Tokio, and Serde; deployed on Railway with Docker.
- Team: **rookieCoders**

## Run locally

```sh
cargo build --release
cargo run --bin night-watch
```

Environment variables: `PORT`, `OPENAI_API_KEY`.

## HTTP API

| Endpoint | Behavior |
| --- | --- |
| `GET /health` | Returns `200` with `{"status":"ok"}`. |
| `POST /decide` | Accepts one JSON event. Returns an acknowledgment, a money decision, or an error. Start a session with `SESSION_START`. |

## Architecture

- **HTTP layer:** Validates events, manages sessions, and processes each session in `seq` order. Duplicate checks ignore `received_at` and unknown fields. Matching duplicates receive the original response without replaying effects; conflicting payloads return `409`. Later events wait for missing sequences subject to a gap timeout and an overall queue deadline.
- **Engine:** Tracks the ledger, holds, and analyst verdicts. It derives facts from each session's events, evaluates rules, and applies the resulting decision to the ledger.
- **Rule compiler:**
  1. Look up rule text in the embedded and in-process cache.
  2. Try deterministic parsing: compile an exact match or abstain.
  3. For unresolved rules, call the OpenAI Responses API with strict Structured Outputs and `gpt-6-luna`. The fast request is hedged and runs in parallel with a high-effort request. A valid high-effort result wins if it arrives by the deadline.
  4. Validate against the keyword table. For model output, check that conditions are grounded in the input and that the outcome agrees when it can be read deterministically.
  5. Drop and log unresolved rule IDs. If a nonempty ruleset compiles no rules, return `422`.

## Tests and replay

```sh
cargo test
cargo run --release --bin replay -- http://localhost:8080 tests/nights/night0.json
```

| Run | Recorded result |
| --- | --- |
| R5b live replay | **907/907** checks across nine test nights. |
| R4b compiler evaluation | **29/29** held-out and **79/79** dev cases. |
| R5b live load test | **140/140** HTTP 200 responses with no output mismatches; **66 ms p50**, **303 ms p95**. |
| R6 combined candidate | **27/27** Cargo tests passed. |
| R6 production replay | **1,592/1,592** checks across 14 nights, including the extension/idempotency regression. |

## AI disclosure

- AI assistants: OpenAI Codex (GPT-6.2 Sol), Claude Opus 5.5, and Gemini 4 Neon (independent judge).
- Runtime model: OpenAI `gpt-6-luna`.
- Video narration: Koushik's own voice.

**Future work:** The OpenRouter decision-model tier (`liquid/d1.3-ultra`) was smoke-tested but not shipped.
