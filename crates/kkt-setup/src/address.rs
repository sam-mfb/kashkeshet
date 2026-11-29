//! The server addresses `kkt setup` and `kkt switch` take: a full address,
//! used as given, or a host and port, completed with the MCP path and the
//! scheme that answers, by one rule for both commands.

use crate::switch::SwitchSteps;
use crate::{HttpsRefused, StepError};

/// Why a server address given could not be used.
#[derive(Debug)]
pub(crate) enum Failure {
    /// The address rule refused it before any server was asked. Its words
    /// never repeat the address, which may hold a secret.
    Refused(StepError),
    /// No server answered as it must at the address, or at either address a
    /// host and port stands for. The problems found, which name only
    /// addresses the rule accepted.
    Failed(StepError),
}

impl Failure {
    /// The problem, whichever it is.
    pub(crate) fn problem(self) -> StepError {
        match self {
            Failure::Refused(problem) | Failure::Failed(problem) => problem,
        }
    }
}

/// Whether `given` is a full address, with its scheme, used as given.
pub(crate) fn is_full(given: &str) -> bool {
    given.contains("://")
}

/// The https and http addresses a host and port stands for: with the path
/// given, else `mcp_path`.
fn forms(given: &str, mcp_path: &str) -> (String, String) {
    let path = match given.contains('/') {
        true => "",
        false => mcp_path,
    };
    (
        format!("https://{given}{path}"),
        format!("http://{given}{path}"),
    )
}

/// Checks `given` by the address rule alone, asking no server: a full
/// address as it is, a host and port as both addresses it stands for. The
/// rule's words never repeat it.
pub(crate) fn validated(
    given: &str,
    mcp_path: &str,
    steps: &dyn SwitchSteps,
) -> Result<(), StepError> {
    if is_full(given) {
        return steps.validate_address(given);
    }
    let (https, http) = forms(given, mcp_path);
    steps.validate_address(&https)?;
    steps.validate_address(&http)
}

/// The full address a server address given to `kkt setup` or `kkt switch`
/// stands for, once a server answers there.
///
/// An address with a scheme (`://`) is full, and stands for itself,
/// unchanged. Anything else is a host and port, such as
/// `kkt.tail1234.ts.net` or `127.0.0.1:7420`, with a path if one is given,
/// else `mcp_path`. It is tried over https. Only when that first https
/// request finds no https there at all ([`HttpsRefused::Absent`]: nothing
/// listens, or the server does not speak TLS) and the host is on this machine
/// ([`on_this_machine`]) is it then tried over http. Any other https
/// failure, such as an untrusted certificate or a server that fails the
/// check, is the answer. Neither command chooses plain http for a server across
/// a network, where the key it checks next would cross in clear: a person
/// who means that gives the `http://` address, which is suggested for a
/// host on another machine whose first https request got no TLS answer at
/// all ([`HttpsRefused::Absent`] or [`HttpsRefused::Unanswered`]).
///
/// Both addresses are checked by the address rule before any is tried or
/// said, so a refused one, such as one holding a password, is refused in
/// the rule's own words, which never repeat it ([`Failure::Refused`]).
pub(crate) fn answered(
    given: &str,
    mcp_path: &str,
    steps: &dyn SwitchSteps,
) -> Result<String, Failure> {
    if is_full(given) {
        return steps
            .check_address(given)
            .map(|()| given.to_string())
            .map_err(Failure::Failed);
    }
    let (https, http) = forms(given, mcp_path);
    steps.validate_address(&https).map_err(Failure::Refused)?;
    steps.validate_address(&http).map_err(Failure::Refused)?;
    let local = on_this_machine(given);
    let refused = match steps.check_https_address(&https) {
        Ok(()) => return Ok(https),
        Err(HttpsRefused::Failed(problem)) => return Err(Failure::Failed(problem)),
        // On this machine, only a server that is not there or does not
        // speak TLS is tried over http.
        Err(HttpsRefused::Unanswered(problem)) if local => return Err(Failure::Failed(problem)),
        Err(HttpsRefused::Unanswered(problem) | HttpsRefused::Absent(problem)) => problem,
    };
    if !local {
        return Err(Failure::Failed(StepError(Box::new(NoHttps {
            https,
            problem: refused,
            http,
        }))));
    }
    // Checked as the https address was, so a refusal reads the same.
    match steps.check_https_address(&http) {
        Ok(()) => Ok(http),
        Err(
            HttpsRefused::Absent(problem)
            | HttpsRefused::Unanswered(problem)
            | HttpsRefused::Failed(problem),
        ) => Err(Failure::Failed(StepError(Box::new(NoneAnswered(vec![
            (https, refused),
            (http, problem),
        ]))))),
    }
}

/// Whether the host of `given`, a host and port with any path, is this
/// machine: `localhost`, or a loopback address such as `127.0.0.1` or
/// `[::1]`. Only an address the rule has accepted is asked about.
fn on_this_machine(given: &str) -> bool {
    let authority = given.split('/').next().unwrap_or(given);
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _port)| host),
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// There is no https at a host on another machine, which setup does not try
/// over plain http: the address tried, the problem found there, and the
/// http address a person may give instead.
#[derive(Debug)]
struct NoHttps {
    https: String,
    problem: StepError,
    http: String,
}

impl std::fmt::Display for NoHttps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {}\nFor a server on another machine, setup tries only https. If the \
             server uses plain http, give its full address, such as {}",
            self.https, self.problem, self.http
        )
    }
}

impl std::error::Error for NoHttps {}

/// No server answered at either address a host on this machine stands
/// for: each address, with the problem found there.
#[derive(Debug)]
struct NoneAnswered(Vec<(String, StepError)>);

impl std::fmt::Display for NoneAnswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut first = true;
        for (url, problem) in &self.0 {
            if !first {
                writeln!(f)?;
            }
            first = false;
            write!(f, "{url}: {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for NoneAnswered {}
