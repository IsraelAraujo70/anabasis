//! everystate: a TLA+ model checker (TLC-compatible). The core is free of direct file-system, clock
//! and process access (see `host`), so it also builds for WebAssembly.
// anabasis: every upstream module is public (anabasis calls the checker as a library) and
// `#[rustfmt::skip]`, so that `cargo fmt --all` leaves upstream's code as it is (see UPSTREAM.md).
// `arena` is anabasis's own module.
pub mod arena;
#[rustfmt::skip]
pub mod ast;
#[rustfmt::skip]
pub mod bundled;
#[rustfmt::skip]
pub mod cfg;
#[rustfmt::skip]
pub mod checker;
#[rustfmt::skip]
pub mod codec;
#[rustfmt::skip]
pub mod cli;
#[rustfmt::skip]
pub mod community;
#[rustfmt::skip]
pub mod compile;
#[rustfmt::skip]
pub mod conform;
#[rustfmt::skip]
pub mod continuation;
#[rustfmt::skip]
pub mod eval;
#[rustfmt::skip]
pub mod hashcons;
#[rustfmt::skip]
pub mod host;
#[rustfmt::skip]
pub mod intern;
#[rustfmt::skip]
pub mod lexer;
#[rustfmt::skip]
pub mod liveness;
#[rustfmt::skip]
pub mod memlimit;
#[rustfmt::skip]
pub mod model;
#[rustfmt::skip]
pub mod modules;
#[cfg(not(target_arch = "wasm32"))]
#[rustfmt::skip]
pub mod par;
#[rustfmt::skip]
pub mod parser;
#[rustfmt::skip]
pub mod pcal;
#[rustfmt::skip]
pub mod pprint;
#[rustfmt::skip]
pub mod simulate;
#[rustfmt::skip]
pub mod states;
#[rustfmt::skip]
pub mod stdlib;
#[rustfmt::skip]
pub mod stepcache;
#[rustfmt::skip]
pub mod stepmemo;
#[rustfmt::skip]
pub mod store;
#[rustfmt::skip]
pub mod symmetry;
#[rustfmt::skip]
pub mod tlcstrings;
#[rustfmt::skip]
pub mod tshash;
#[rustfmt::skip]
pub mod value;
#[cfg(target_arch = "wasm32")]
#[rustfmt::skip]
pub mod wasm;

// The command (main.rs) is the only user of the library; the WebAssembly build exports its own entry
// points (wasm.rs). Private modules let the compiler report what nothing uses.
pub use cli::{run_cli, run_java_shim};
pub use eval::set_stack_limit;
#[cfg(not(target_arch = "wasm32"))]
pub use host::{exit_now, NativeHost};
pub use pprint::ppr_width;
