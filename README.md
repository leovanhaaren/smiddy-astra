# smiddy

A terminal conversation you can leave running. One session per profile for now.
Requires current stable Rust on macOS or Linux.

## Try it without an account

Build with `cargo build --locked --release`.
With OpenSSL 3 and uv, run this local HTTPS exercise (three successive visits to one profile):

```sh
uv run --no-project --with pyte==0.8.2 python tests/fixture.py target/release/smiddy
```

Type a question, press Enter, then Ctrl+Q as soon as the reply starts.
The exercise opens the same conversation again and changes the system prompt from “first” to “second”.
Wait for the first answer, then send another question and compare the endings.
Use Ctrl+Q to leave each visit. The exercise removes its temporary data after visit three.

## OpenRouter (billable)

1. Set `OPENROUTER_API_KEY` privately in the environment that **starts** the daemon. A later client cannot change it.
2. Run `target/release/smiddy`. This creates `~/.smiddy`; override with `SMIDDY_HOME` (absolute, short, private, owner-only directory under a trusted path).
3. Review the model and token limit in that directory's `config.json`. Set `enabled` to true only when ready to pay for requests. Set it back to false to block new dispatches. Edit `prompts/system.md` before sending. Changes apply to the next admission, not a running turn.
4. Type while connecting. Enter sends when connected. Backspace edits; Ctrl+C shelves a draft, Ctrl+U swaps it back. With no draft Ctrl+C cancels the current attempt locally, not necessarily provider billing. PgUp/PgDn scroll recent output; End follows the tail. Ctrl+Q detaches, discarding local drafts.
5. Reopen with the same executable and profile. To change versions or refresh credentials, detach clients and run `target/release/smiddy stop` with that profile. It requests a drain, not a forced shutdown. Wait for the socket to disappear before starting again.

## Boundaries

The daemon serializes one conversation and its SQLite writes on one runtime thread. It records admission before dispatch intent, intent before HTTP, and timed frame groups before display. A durable admission without intent can start after restart. An intent without settlement becomes interrupted: Ctrl+R retries the latest interrupted attempt with the original inputs and **may cost again**. Never assume an uncertain submission failed; check the transcript before sending again. Only complete pairs enter history. A storage fault stops dispatch; fix storage and restart to recover. Keep the whole profile private, including WAL files. Back up the directory with the daemon stopped. No power-loss guarantee.

The OpenRouter route uses streaming Chat Completions, not tools. The local exercise uses the same decoder, a separate loopback-only certificate and a dummy credential. Offline tests do not certify live access. Transport errors and headers stay out of the log; known key matches are rejected or marked omitted. Arbitrary text can still contain secrets. Trust the profile, its ancestors and processes running as your user. This is not a sandbox.

Limits: 32 KiB draft and system prompt each, 512 KiB per answer or reasoning stream, 8 MB response, 5 minutes per request. The client keeps a rolling window of recent text; older events stay on disk. Use a fresh profile if history exceeds local or model limits. There is no automatic pruning.

## Verify

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo build --locked --release
uv run --no-project --with pyte==0.8.2 python tests/journey.py target/release/smiddy
uv run --no-project --with pyte==0.8.2 --with psutil==7.2.2 python tests/baseline.py target/release/smiddy
```

The benchmark writes JSON lines. Each startup case uses three batches of 50 launches (stopped daemon, warm attach, warm with a 400 KiB answer). Times measure parsed 80×24 PTY output, not physical paint. Summary triples are median, p95, worst in milliseconds. Resource arrays are daemon then client, CPU seconds and RSS bytes. The local peer sends 1,000 content fragments plus framing. The observer samples committed events and database sizes; timestamps are monotonic nanoseconds, not exact fsync times. Use `--smoke` for a short plumbing check, not a baseline.
