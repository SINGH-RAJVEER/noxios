# noxi-system provenance

`noxi-system` is project-owned source at https://github.com/SINGH-RAJVEER/nix-rs under `crates/noxi-system/`. It implements the native `noxi flake`, `noxi system` and `noxi snapshot` operations on top of the workspace's flake, store and command crates. It copies no CppNix or Snix source. The NixOS generation semantics it follows (`build`, `test`, `boot`, `switch`, `dry-activate`, the system profile and `switch-to-configuration`) are the documented behavior of NixOS and of CppNix 2.35.2's profile handling, recorded in `docs/system.md`.

The crate is GPL-3.0-or-later; [LICENSE](LICENSE) holds the text.

## deploy-rs

`src/confirm.rs` is adapted from `src/bin/activate.rs` and `src/lib.rs` of [deploy-rs](https://github.com/serokell/deploy-rs), revision `0dda8bf218e333833cb7490fab343f86c5e26237`, copied on 2026-12-23. It keeps upstream's copyright lines and stays under MPL-2.0, whose text is in [LICENSE.deploy-rs](LICENSE.deploy-rs). The rest of the package is GPL-3.0-or-later; MPL-2.0 section 3.3 allows the combined program to be distributed under it.

The canary protocol and the order of rollback and report are upstream's. Watching with inotify on Tokio is replaced by polling on the calling thread, and the removal of the canary decides between a confirmation and a timeout that arrive together. `src/deploy.rs` was written for noxi; upstream's `deploy.rs` was its model for the order of the SSH commands.
