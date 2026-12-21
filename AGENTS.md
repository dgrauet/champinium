# AGENTS.md — Champinium

P2P sharing platform for content with declared provenance (video, image, audio): every
publication states, signed by its creator, whether it is AI-generated, AI-assisted,
captured or undeclared — a claim, not a proof (ADR 0010). Popcorn Time-like UX, opposite
architecture: **native, not Electron; decentralised down to discovery, no central API.**

> Every coding agent reads this file (`CLAUDE.md` is a symlink to it).
> Detailed progress: [`docs/status.md`](docs/status.md). FFI contract table:
> [`docs/ffi-contract.md`](docs/ffi-contract.md). The initial architecture spec is a local
> design artefact, outside the repo.

## NON-negotiable principles

1. **Fully native, 3 OSes.** No webview / Electron / Tauri.
   macOS = Swift/SwiftUI · Windows = C#/WinUI 3 · Linux = GTK4 (gtk-rs).
2. **Decentralised & as stateless as possible.** No mandatory central component: no server
   DB, no stateful API, no storage we own. All state lives in the network or in a local
   cache. The remaining bootstrap & relay nodes are STATELESS and trivially multipliable
   by anyone.

## Architecture: shared Rust core + 3 native fronts

All logic lives in **`crates/champinium-core`** (Rust, tokio/libp2p), exposed to the UIs
through **UniFFI**. The ×3 only touches presentation — **no business logic in the fronts.**

- **P2P**: rust-libp2p (TCP/QUIC) — Kademlia (provider records for roots, dedicated
  protocol), gossipsub, bitswap, relay-v2 + DCUtR, identify/ping.
- **Discovery**: Kademlia provider records per root (who holds which manifest / tag CID —
  not every segment, see ADR 0012).
- **Feeds**: signed gossip records (primary) + durable IPNS (deferred past the MVP).
- **Catalogue**: *home-made* CRDT rebuilt locally by listening to gossipsub.
- **Storage**: content-addressed (CID) + local LRU cache.
- **Identity**: Ed25519 → PeerID/DID. All content and every feed is SIGNED.
- **Playback**: native per OS — AVPlayer / Media Foundation / GStreamer (no hls.js).
- **Moderation**: node-side engine, two checkpoints, signed denylists (see below).

## Bindings

- Single source of truth = `champinium-core`. Bindings are **generated at build time**
  (never committed, see `.gitignore`).
- Swift: UniFFI → XCFramework. C#: `uniffi-bindgen-cs`. Linux/GTK: uses the Rust crate
  directly (no FFI).
- ⚠️ **Async over FFI = technical risk #1.** Any async function or event stream exposed
  must be prototyped and tested EARLY towards Swift AND C#.
- C#: everything `uniffi-bindgen-cs` generates (`bindings/csharp/champinium_core.cs`) is
  **`internal`**. A `public` property of a `public` view-model class whose type comes from
  the binding fails with CS0053 ("Inconsistent accessibility"), followed by cascading
  `WMC0001 Unknown type` errors in the XAML: declare such properties `internal` (XAML only
  binds public strings/bools), or expose a derived string. This only surfaces in the
  `windows-app` CI job.

## Conventions per language

- **Rust (core, cli, bootstrap, relay, GTK)**: edition 2021, clean `cargo fmt` +
  `cargo clippy -- -D warnings` before committing. Errors via `thiserror`/`anyhow`
  (never `unwrap()` on a network path). Async = tokio. Types exposed through UniFFI carry
  `#[uniffi::export]` / `#[derive(uniffi::*)]`.
- **Swift (macOS)**: SwiftUI, no business logic (delegates to the core). `swiftformat`
  (config `apps/macos/.swiftformat`, linted in CI).
- **C# (Windows)**: WinUI 3, light MVVM, async/await on the core's functions.
- **Every front**: non-presentation logic in a front is an architecture bug — move it into
  the core.

## Moderation — MANDATORY safeguard (never disable)

Central deletion is impossible by construction → node-side moderation, **on by default**:
- **Checkpoint #1 (local ingestion)**: hash match against known databases → refused on a
  match.
- **Checkpoint #2 (reception, BEFORE any reseed)**: hash match + subscribed signed
  denylists → DROP, no reseed, P2P report. Applies whatever the source (public IPFS interop
  exposes non-Champinium peers' content).
- **Compiled project key, list fetched from the network** (ADR 0011): the binary only
  embeds a **trust anchor** (`deny/project.issuer`, the PeerId of the project list's
  issuer), which can be neither removed nor disabled; the signed list itself is a DHT
  record (`champinium-denylist/v3`, signed `seq`, LWW) fetched and updated without a new
  release. Federated (per-node, subjective) model beyond the project issuer.

## Ranked risks

1. **Persistence** — content without a seeder disappears. Mitigation: proactive seeding by
   subscribers (each subscriber keeps and re-serves what it follows, under quota, two-stage
   eviction) + opt-in seeding of what I watch outside subscriptions (`seed_watched`,
   ADR 0014) + pins (own content auto-pinned, plus any manually pinned manifest);
   maintenance (root re-announcement + feed republication) **built into the node**, started
   on the first `listen` whoever holds it (front, CLI, daemon), first pass as soon as a
   first peer is connected (bootstrap, mDNS or manual connection) — never a pass or a
   success log without a peer — so a restarted GUI node re-serves what it holds with no
   daemon running (ADR 0014); optional Arweave cold storage (ADR 0008) shipped in core + CLI
   (CS-a) behind the opt-in `cold-storage` feature **as a CID-verified retrieval fallback
   only** (archiving deferred, see "Current state").
2. **Async FFI** — tokio async/streams → Swift AND C#. Mitigated by the Phase 0 spike.
3. **Decentralised moderation** — two checkpoints, signed denylists.
4. **Decentralised search is unsolved** — DHT tags + local index; limits accepted.
5. **Video costs** — opt-in cold storage (CS-a, `cold-storage` feature) shipped as a
   **retrieval fallback only**; creator-pays archiving (per chosen publication, quote shown)
   stays designed (ADR 0008) but **deferred** for lack of a CVE-free `rsa` crate.
6. **NAT traversal** — relay-v2 + DCUtR; stateless, multipliable relays.
7. **Multi-OS signing** — Apple notarisation / Authenticode / Flatpak (Phase 6).
8. **×3 UI maintenance** — mitigated by zero logic in the fronts.

## Directory layout

```
crates/champinium-core/   shared Rust core (UniFFI) — ALL the logic
crates/champinium-cli/    debug tool (Phase 1+)
infra/bootstrap/          stateless rendezvous node
infra/relay/              stateless NAT relay
apps/macos/               SwiftUI (SwiftPM/Xcode)
apps/windows/             WinUI 3 (.sln, C#)
apps/linux/               GTK4 (gtk-rs)
bindings/                 generated at build time (git-ignored)
deny/                     moderation trust anchor (compiled project key)
docs/                     documentation
packaging/flatpak/        Flatpak manifest of the Linux front (Phase 6)
```

## Build

`just` orchestrates everything. `just build-core` builds the core; `just gen-swift` /
`just gen-csharp` regenerate the bindings; `just check` runs fmt + clippy + tests;
`just macos-build` builds the macOS app. See the root `justfile`.

- The GTK front (`--features gui`) builds on macOS (GTK4 + GStreamer found by
  `pkg-config`): run `cargo clippy -p champinium-linux --features gui -- -D warnings`
  before relying on the `linux-gui` CI job. The Windows front is only validated by the
  `windows-app` CI job.
- `xcodebuild -create-xcframework` may need `xcodebuild -runFirstLaunch` after an Xcode
  update ("failed to load a required plug-in").
- CI tracks the latest `stable` (`rust-toolchain.toml`). With an older local toolchain,
  `cargo update -p <crate>` can downgrade unrelated entries through the MSRV-aware resolver:
  `rustup update stable` first.

## Tests

`crates/champinium-core/tests/proactive_seed.rs`
(`quota_pressure_reaches_a_fixpoint_without_oscillation`,
`subscribing_proactively_seeds_publication_without_any_read`) fails intermittently on
`test (windows-latest)` only: rerun the job before suspecting a regression. The slow runner
catches one swap before the fixpoint (quota eviction doesn't call `stop_providing`, so the
local node counts in the first item's replication).

## Current state

Detailed progress (phases done, in progress, caveats, latest release) is in
[`docs/status.md`](docs/status.md): read it before working on a phase, update it as the
phase moves.

## Coordination rule: THE CONTRACT IS THE UniFFI BOUNDARY

The core's **UniFFI surface** (functions/types annotated `#[uniffi::export]` /
`#[derive(uniffi::*)]` in `crates/champinium-core`) is the **shared contract**.

- UI agents code **AGAINST this contract**, never against the implementation.
- **Only the CORE agent** changes the UniFFI surface. It **versions** it
  (`CONTRACT_VERSION` in `lib.rs`).
- UI agents **NEVER change** the core. When they need a missing capability, they **open a
  contract change request** (see the protocol below) — no ad hoc native workaround.

The full table of the current contract is in [`docs/ffi-contract.md`](docs/ffi-contract.md).

## Agent scope → repo directories

| Agent | Owned directories | SPEC |
|---|---|---|
| **CORE** (`rust-core`) | `crates/champinium-core/`, `crates/champinium-cli/` | [`crates/champinium-core/SPEC.md`](crates/champinium-core/SPEC.md) |
| **macOS** | `apps/macos/` | [`apps/macos/SPEC.md`](apps/macos/SPEC.md) |
| **Windows** | `apps/windows/` | [`apps/windows/SPEC.md`](apps/windows/SPEC.md) |
| **Linux** | `apps/linux/` | [`apps/linux/SPEC.md`](apps/linux/SPEC.md) |
| **INFRA & BUILD** | `infra/`, `deny/`, `justfile`, CI, packaging | [`infra/SPEC.md`](infra/SPEC.md) |

> Note: the plan's "rust-core" scope is the `crates/champinium-core` crate (not renamed, to
> keep the workspace wiring intact). `bootstrap`/`relay` live under `infra/`.

## The 5 agents

1. **CORE AGENT** — P2P (libp2p), DHT, content-addressed storage, signed feeds, CRDT
   catalogue, ffmpeg orchestration, moderation engine, identity/keys.
   **SOLE owner of the UniFFI surface**; defines and versions the contract.
   Owns the core's tests and the early async-FFI prototype.
2. **macOS AGENT** — SwiftUI; consumes the generated Swift bindings; AVPlayer playback;
   **launchd** agent for seeding outside the UI.
3. **Windows AGENT** — C#/WinUI 3; consumes `uniffi-bindgen-cs`; Media Foundation
   playback; **Windows Service** for seeding outside the UI.
4. **Linux AGENT** — GTK4/gtk-rs; uses the crate **directly** (no FFI); GStreamer
   playback; **systemd user service** for seeding outside the UI.
5. **INFRA & BUILD AGENT** — **stateless** bootstrap & relay (+ "run your own" doc);
   format/publication of the **signed denylists** + default denylist; build orchestration
   (justfile: core → 3 binding sets → 3 apps); multi-OS CI; packaging/signing (doc).

## Safeguards shared by ALL agents

- **Moderation on by default, not bypassable.** No agent writes a code path that bypasses
  hash matching at ingestion or denylist enforcement. **Reseeding matched content is
  forbidden by design.**
- **Decentralised / stateless.** No agent introduces a dependency on a central service
  required for operation.
- **Contract boundary.** A UI agent needing a new capability **opens a contract change
  request** to the CORE agent; no ad hoc native workaround.
- **Atomic Conventional Commits scoped by area**: `feat(core):`, `fix(macos):`,
  `feat(win):`, `fix(linux):`, `ci(infra):`… (checked by the `conventional commits` CI job).

## Contract change protocol (versioned)

1. **Request.** The UI agent describes the capability it needs (desired signature, types,
   sync/async) in its PR/issue, prefixed `contract-request:`.
2. **Design.** The CORE agent designs the signature, implements it behind
   `#[uniffi::export]`, **increments `CONTRACT_VERSION`**, and adds an entry to the
   **contract table** in [`docs/ffi-contract.md`](docs/ffi-contract.md) (the contract
   lives there).
3. **Announcement.** The core commit is `feat(core): contract vN -> vN+1` and lists the
   functions added/changed/removed.
4. **Regeneration.** The INFRA agent regenerates the 3 binding sets
   (`just gen-bindings`); UI agents update their code against the new surface.
5. **Compat.** Fronts can check `contract_version()` at startup to detect a binary
   incompatibility.

Generated bindings are **never committed** (git-ignored): the Rust surface + the contract
table are the only source of truth.

## Recommended work order per phase

**Principle: core and contract first; fronts next, against generated bindings; infra in
parallel.**

- **Phase 0 (async FFI de-risking)** — CORE extends the contract with a real `async fn` + a
  `Stream<Event>`. INFRA wires the generation of the 3 binding sets into the justfile/CI.
  The 3 UI agents consume the stub and display the event.
  *Exit: a tokio event shows up in all 3 fronts.*
- **Phase 1 (bare P2P)** — CORE (libp2p Swarm, CID blockstore, identity) +
  `champinium-cli`. INFRA: stateless bootstrap. Fronts idle (the P2P contract is not
  exposed in the UI yet).
- **Phase 2 (signed publication)** — CORE (ffmpeg→HLS, signed feeds, CRDT, moderation
  checkpoint #1); INFRA: denylist format + default denylist.
- **Phase 3 (macOS MVP)** — CORE exposes the catalogue + playback contract; the **macOS**
  agent builds the UI (catalogue + AVPlayer), checkpoint #2 active.
- **Phase 4 (3-OS parity + NAT)** — **Windows** & **Linux** agents in parallel against the
  same contract; INFRA: relay + per-OS seeding (launchd/service/systemd).
- **Phases 5-6** — robustness / federated moderation (CORE + INFRA); packaging/signing
  (INFRA).

## CI and the macOS runner budget

GitHub's macOS runners are scarce (jobs can queue for hours), so the macOS jobs in
`.github/workflows/ci.yml` are a final check, not the development loop: run the full
local gate before pushing and push a pull request once it is ready, not every commit.
They run on pull requests that change code, and with the full matrix on release PRs,
weekly and on demand (`gh workflow run CI`); they are skipped on draft PRs, docs-only
changes and pushes to `main`. Pull requests run them only when they touch the macOS surface (`apps/macos/`, the bindings, `ffi.rs`/`lib.rs`, `Cargo.lock`, the toolchain or CI); the Rust core is covered by the Linux and Windows jobs. Policy: `.github/scripts/ci-plan.sh`.
