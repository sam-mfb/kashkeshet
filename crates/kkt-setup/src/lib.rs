//! `kkt setup`: what this machine is set up as (a server run as a service, a
//! server in Docker, or a client of a server elsewhere), the record that
//! says so, and which server this machine's clients use (`kkt switch`
//! changes it). It also decides which server installed with no record is
//! here.
//!
//! The caller reads what is installed, answers questions through [`Ask`],
//! and carries out what is decided here, so every rule here is tested
//! directly.

mod address;
mod adopt;
pub mod ask;
mod flow;
mod flow_error;
mod local;
mod record;
mod step;
mod switch;
#[cfg(feature = "testing")]
pub mod testing;
#[cfg(test)]
mod tests;

pub use adopt::{
    AdoptError, AdoptSteps, BothInstalled, NotDefaults, Unrecorded, service_runs_defaults,
    unreadable_service, unrecorded_here, unrecorded_service,
};
pub use ask::{Ask, AskError, LineError, Lines, Question, unanswered};
pub use flow::{Answers, ClientKey, Installed, Purpose, Steps, run};
pub use flow_error::{ResumeFrom, SetupError, Stopped, UnfinishedAdvice};
pub use local::{NoRecord, recorded_setup};
pub use record::{
    DockerSetup, InstallCheck, Mode, Record, RecordError, RecordProblem, RenderError, Server,
    SetupFile, TailscaleLogin, Unfinished,
};
pub use step::{HttpsRefused, StepError};
pub use switch::{Switch, SwitchError, SwitchSteps, Target, switch};

use std::path::{Path, PathBuf};

/// The setup record `kkt setup` writes, in the config directory.
const SETUP_FILE_NAME: &str = "setup.toml";
/// Where `kkt setup` notes a server it installed but did not record, in the
/// config directory.
const SETUP_UNFINISHED_FILE_NAME: &str = "setup-unfinished.toml";
/// The `written_by` of a record `kkt setup` wrote for a service it found
/// installed with no record, whose version nothing says. `kkt upgrade`
/// always installs such a service again.
const SETUP_UNKNOWN_VERSION: &str = "unknown";

/// Whether `written_by`, the version a record names, says that version is
/// not known: the record adopts a service whose version nothing says.
pub fn version_not_known(written_by: &str) -> bool {
    written_by == SETUP_UNKNOWN_VERSION
}

/// Where the setup record is: `setup.toml` in kkt's config directory,
/// `config_dir`, beside the config file and the access key.
pub fn record_path(config_dir: &Path) -> PathBuf {
    config_dir.join(SETUP_FILE_NAME)
}

/// Where an unfinished setup is noted: `setup-unfinished.toml` beside the
/// record, in `config_dir`.
pub fn unfinished_path(config_dir: &Path) -> PathBuf {
    config_dir.join(SETUP_UNFINISHED_FILE_NAME)
}
