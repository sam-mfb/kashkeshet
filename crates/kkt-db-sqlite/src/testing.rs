//! What a program's tests use to see an upgrade at a moment of their
//! choosing.

use std::path::Path;
use std::time::Duration;

/// The variable that names a file an upgrade's check waits for, once its
/// file at the staging folder's name holds its mark and before anything
/// else: a test kills the program there, or makes the file to let it go
/// on. Unset, nothing waits.
pub const PAUSE_AFTER_CHECK_FILE: &str = "KKT_DB_SQLITE_PAUSE_AFTER_CHECK_FILE";

const BETWEEN_LOOKS: Duration = Duration::from_millis(10);

/// Waits while [`PAUSE_AFTER_CHECK_FILE`] names a file that is not there.
pub(crate) fn pause_after_check_file() {
    let Some(go_on) = std::env::var_os(PAUSE_AFTER_CHECK_FILE) else {
        return;
    };
    while !Path::new(&go_on).exists() {
        look_again();
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "a test's pause, on only with the testing feature, which no release has"
)]
fn look_again() {
    std::thread::sleep(BETWEEN_LOOKS);
}
