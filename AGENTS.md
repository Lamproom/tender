# Tender

Nano Banana image quota tracker, paid Gemini API Prepay wrapper, Waybar lamp, and GTK4 layer-shell drawer (`tender-board`).

## Crates

- `tender-core`: everything but the surfaces. `guard` (the checks before a purchase and the reservation), `ledger` (state, ledger, in-flight markers), `batch/` (manifest, job records, remote calls, collecting), `api` (one image), `http` (the only place that holds the Gemini key), `suno` (tender's own Suno OAuth sign-in and balance read; the token stays in an owner-only state file because it rotates on every refresh), `image_out`, `snapshot` (what every surface shows), `lamp`, `antigravity`, `waybar`. No Wayland/GTK4.
- `tender`: CLI and Waybar module. `args` is the strict parser; `tests/cli.rs` runs the binary against a fake API on loopback.
- `tender-board`: Linux GTK4 + `gtk4-layer-shell` drawer on `bar-anchor`'s shared drawer, look and widgets (`style.css` holds only tender's own widgets, in `@ba_` tokens), with headless Broadway screenshot support (`GDK_BACKEND=broadway tender-board --shot out.png [overview|ledger]`).

## Build and test

Check `free -g` has at least 16 GB available, then run under `lowprio`:

- `lowprio cargo fmt --all -- --check`
- `lowprio cargo test --workspace --locked`
- `lowprio cargo clippy --workspace --all-targets --locked -- -D warnings`
- `lowprio cargo build --workspace --release --locked`

## Money rules

- Change `state.json` only through `State::update`. Saving a copy loaded before a request undoes a lock or top-up made meanwhile.
- Every purchase goes through `guard::reserve`, and its guard lives until the real cost is in the ledger. Its marker is in `state_dir/active`; a marker whose lock nobody holds is a call that died, and is logged at its estimate.
- Work between the reservation and the paid request ends in `guard::recheck_then`, so a lock made meanwhile still stops it.
- Log a cost before doing anything else that can fail. A bookkeeping failure after a purchase is a warning, never a failed command: callers retry failures.
- A batch is submitted only after its record is on disk, and gets `collected_at` only when every billed image is saved or logged as lost. A stopped batch stays outstanding while the API holds images that finished first.
- Errors a caller must act on differently carry an `error::Kind`; its number is the exit code and is documented in `--help`, README and the skill.
- API text is stored or printed only through `ApiClient::scrub`.

## Isolation

Set `TENDER_CONFIG_DIR`, `TENDER_STATE_DIR`, `TENDER_RUNTIME_DIR`, `TENDER_ANTIGRAVITY_BRAIN_DIR`, `XDG_RUNTIME_DIR`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME` and `BAR_ANCHOR_RUNTIME_DIR` to test away from the live desktop. Without `XDG_RUNTIME_DIR` or `BAR_ANCHOR_RUNTIME_DIR` a test board tells every live drawer to hide and shares their mouse binds; without `XDG_CONFIG_HOME` it loads the live `~/.config/bar-anchor/style.css`; without `XDG_STATE_HOME` it loads the live suite theme. `TENDER_API_ROOT=http://127.0.0.1:<port>` points Gemini calls at a local fake, and `TENDER_SUNO_ROOT` does the same for Suno (its sign-in under `/oauth`), `TENDER_ELEVENLABS_ROOT` for ElevenLabs and `TENDER_MESHY_ROOT` for Meshy. Unset, each goes to the live service.

## Release

Bump `version` in `Cargo.toml`, write `docs/releases/<version>.md`, commit and push, then run:

```sh
lamproom-release v<version>
```

It is bar-anchor's `tools/release.sh`, driven by `release.toml`: it tests, builds in Docker, tags, publishes the GitHub release, updates `lamproom-pkgbuilds`, and installs `lamproom-tender-bin` here. There is no CI. `lamproom-release --dry-run --head` builds without publishing.

## Notes

- Commits are conventional, atomic, with no `Co-Authored-By` trailer.
- Never use em dashes or en dashes anywhere in prose, docs, or comments.
- Enable the pre-push hook once per clone: `git config core.hooksPath .githooks`. It is a verbatim copy of bar-anchor's `tools/pre-push`: change it there and copy it over.

## The installed copy

This desk runs the released package, `lamproom-tender-bin`, in `/usr/bin`, installed by the release above.

Never copy a build into `~/.local/bin`: a shell would find that one and the
bar the other. Test a build from `target/`, isolated as above.
