# ADR 0016 - Apple Silicon support and prebuilt release artifacts

- **Status:** Accepted 2026-12-03 for platform and distribution scope.
- **Amends:** ADR 0013 decisions 1-5 for Apple Silicon and the two supported release artifacts. ADR 0012 remains superseded. ADRs 0010, 0011, 0014 and 0015 remain binding at their respective boundaries.

## Context

ADR 0013 concentrated verification on Linux x86_64 when that was the team's only platform. The team now also needs macOS on Apple Silicon. A ready-made binary is part of that support. Native CI and an actual Mac test are needed because a successful cross-link cannot establish process identity, terminal behavior or release readiness.

## Decision

1. **Platform scope.** Support Linux x86_64 and `aarch64-apple-darwin` on macOS 15 or newer. Set `MACOSX_DEPLOYMENT_TARGET=15.0` for the macOS build. Reject Intel macOS, Windows and other unsupported targets at build time. Keep the platform surface typed, with a Darwin implementation in `src/platform/macos.rs` and target selection at platform and build boundaries. Eligible upstream Darwin code may be adapted within this scope.
2. **Identity and lifecycle.** Preserve Zynk's same-uid, pane-tree and generation-pinned peer authority, exact foreground-process selection, managed resume and receipt contracts. Use native kernel process and socket facts on Darwin. Absent, stale or inconsistent identity evidence refuses the operation. PTY, descriptor, process-group cleanup and bounded waits must satisfy the same ownership and failure contracts as Linux. No platform fallback establishes identity from detection or a bare PID.
3. **Database bundles.** Extend ADR 0011's atomic no-replace move to macOS using `renamex_np(RENAME_EXCL)` or an equivalent native primitive that proves the same contract. Preserve Linux `renameat2(RENAME_NOREPLACE)`. If a supported filesystem cannot perform the atomic operation, refuse it. Do not implement the move as a copy or a destructive replacement.
4. **Required checks.** Require hosted Linux x86_64 and native macOS arm64 build, clippy and applicable full tests on the reviewed candidate. Use Ubuntu 26.04 and macOS 15 runners for the required functional lanes. Verify pinned Rust and Zig, native libghostty-vt linkage and the macOS deployment-target metadata. Every release also needs a real Apple Silicon hardware pass with a separate target, config, socket and database. The operator tests the exact macOS artifact before public attachment.
5. **Distribution.** Keep crates.io and documented source builds with pinned Rust and Zig. macOS source builds also need Xcode Command Line Tools. Provide a GNU Linux x86_64 artifact with glibc 2.35 floor and a macOS arm64 artifact from the exact signed release tag. Build the Linux artifact in Ubuntu 22.04 userland, using a pinned equivalent if the hosted image retires. Inspect ELF version needs and smoke the artifact on the floor. Audit the Mach-O artifact natively. Publish both artifacts and their SHA-256 checksums on GitHub Releases. macOS uses normal arm64 link-time ad hoc signing, without Developer ID signing or notarization.
6. **Install and release gates.** The checksum-verifying installer uses both prebuilt targets and defaults to `$HOME/.local/bin/zynk`. It requires explicit consent to replace an owned executable and documents PATH and removal. GitHub is the artifact origin. The static distribution endpoint publishes the installer and release catalog under a separate operator gate. Bump, push, tag, artifact build, crates.io publish and GitHub release remain individually operator-gated. `zynk update` stays fail-closed until a separate signed-update decision and implementation. Homebrew and Nix distribution remain retired.

## Consequences

- Platform-specific code and fixtures are now required for two supported targets. Type boundaries and platform parity tests keep OS details out of shared product logic.
- Review must establish real Darwin identity, process cleanup and DB move behavior. If a Darwin primitive cannot preserve a contract, the limitation needs an explicit decision before a public behavior changes.
- CI and release evidence include two targets. The functional Linux runner and the Linux artifact build baseline have different purposes and are recorded separately.
- Portable release artifacts and an installer reduce setup effort. The tag, tested binary, release checksum and endpoint publication each carry a verifiable provenance link.
