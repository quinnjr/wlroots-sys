# wlroots-sys

Rust bindings to [wlroots](https://gitlab.freedesktop.org/wlroots/wlroots).

| Crate | Description |
|---|---|
| [`crates/wlr-sys`](crates/wlr-sys) | Raw FFI bindings to wlroots 0.20 |
| [`crates/wlr`](crates/wlr) | Safe bindings, built on `wlr-sys` |

Both live in one workspace so the wrapper cannot drift from the bindings it
wraps — which matters, because wlroots breaks its API every minor release.

`wlr-sys` is raw: pointers, pervasive `unsafe`, no lifetimes. `wlr` is where the
ownership problem is solved — wlroots frees objects whenever it likes, announced
by a `destroy` signal, so `wlr` hands handlers borrow-scoped handles that cannot
outlive the call they were passed to, and keys long-lived state by an id that
self-cleans when the object dies.

## Versioning

Each crate's minor version tracks the wlroots minor version — see
[`crates/wlr-sys/README.md`](crates/wlr-sys/README.md#versioning).

## Quick start

```sh
# Requires wlroots 0.20 + headers, libclang, and wayland-scanner.
cargo test --workspace
cargo run -p wlr-sys --example headless
```

Any wlroots 0.20 works, but 0.20.3 or later is recommended: before it, a
compositor that offers `zwlr_output_manager_v1` aborts when an output without
a fixed mode is switched on while one client has known it since before it was
switched off and another has connected since.

See [`crates/wlr-sys/README.md`](crates/wlr-sys/README.md) for requirements,
feature flags, and how the crate interoperates with the wayland-rs ecosystem,
and [`crates/wlr/README.md`](crates/wlr/README.md) for which `wlr` version binds
which wlroots.

## Design

- [`docs/superpowers/specs/2026-07-29-wlr-sys-design.md`](docs/superpowers/specs/2026-07-29-wlr-sys-design.md) — the bindings
- [`docs/superpowers/specs/2026-08-03-wlr-safe-wrapper-design.md`](docs/superpowers/specs/2026-08-03-wlr-safe-wrapper-design.md) — the safe wrapper, including the limitations found while building it

## License

MIT.

## Contributing

This repo follows git-flow with long-lived `support/*` branches per wlroots
minor. See [CONTRIBUTING.md](CONTRIBUTING.md).
