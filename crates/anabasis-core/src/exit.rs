//! The exit codes of `anabasis`, which never depend on the cause of a result.

pub const EXIT_OK: u8 = 0;
pub const EXIT_FAIL: u8 = 1;
pub const EXIT_INCONCLUSIVE: u8 = 2;
pub const EXIT_INVALID_INPUT: u8 = 3;
/// `explore --require`: no bug, but an action that had to happen was never seen done.
pub const EXIT_NOT_OBSERVED: u8 = 4;
