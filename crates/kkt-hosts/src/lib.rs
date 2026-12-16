//! Which `Host` header values the server answers to. Checking `Host` blocks
//! DNS rebinding: a web page whose own name has been pointed at this machine
//! still sends its own name, which is not on the list.
//!
//! Loopback names are always allowed; the operator can add more, such as
//! `host.docker.internal` or a Tailscale name. An entry without a port
//! allows any port; an entry with a port allows only that port.
//!
//! [`check_bind`] checks the address the server listens on.
//! [`public_address`] checks a configured public address, for a product
//! that must publish absolute addresses of its own.

use std::fmt;
use std::net::{Ipv6Addr, SocketAddr};

/// `Host` names the server always accepts, on any port, for both `/mcp` and
/// the web page. `--allow-host` adds more. See `hosts`.
const ALWAYS_ALLOWED_HOSTS: &[&str] = &["localhost", "127.0.0.1", "::1"];

/// A setting the server refuses to start with, as checked here: the
/// setting's name and why.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{name} {rule}")]
pub struct SettingError {
    pub name: &'static str,
    pub rule: String,
}

impl SettingError {
    pub fn new(name: &'static str, rule: impl Into<String>) -> SettingError {
        SettingError {
            name,
            rule: rule.into(),
        }
    }
}

/// The host names the server answers to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowedHosts {
    /// Every `Host` is accepted. Only for the web preview, which has no real
    /// data; never for the server.
    any: bool,
    /// The loopback names followed by the operator's.
    hosts: Vec<Host>,
    /// The operator's names as given, for the record of the server run.
    extra: Vec<String>,
}

impl AllowedHosts {
    /// The loopback names plus `extra`. Each extra entry is a host name or
    /// IP address with an optional port, such as `host.docker.internal` or
    /// `[fd7a::1]:7420`. Any other entry is refused, naming the setting
    /// `allow_host`.
    pub fn new(extra: &[String]) -> Result<AllowedHosts, SettingError> {
        let mut hosts = Vec::with_capacity(ALWAYS_ALLOWED_HOSTS.len() + extra.len());
        for name in ALWAYS_ALLOWED_HOSTS.iter().copied() {
            match parse(name) {
                Some(host) => hosts.push(host),
                None => {
                    return Err(SettingError::new(
                        "ALWAYS_ALLOWED_HOSTS",
                        format!("must hold host names, not {name:?}"),
                    ));
                }
            }
        }
        for name in extra {
            match parse(name) {
                Some(host) => hosts.push(host),
                None => {
                    return Err(SettingError::new(
                        "allow_host",
                        format!(
                            "must be a host name or IP address with an optional port \
                             (such as host.docker.internal), not {name:?}"
                        ),
                    ));
                }
            }
        }
        Ok(AllowedHosts {
            any: false,
            hosts,
            extra: extra.to_vec(),
        })
    }

    /// Accepts every `Host`. For the web preview only, so it can be viewed
    /// from another machine under any name; it serves only simulated data.
    pub fn any() -> AllowedHosts {
        AllowedHosts {
            any: true,
            hosts: Vec::new(),
            extra: Vec::new(),
        }
    }

    /// True if a request whose `Host` header is `header` may be served.
    pub fn allows(&self, header: &str) -> bool {
        if self.any {
            return true;
        }
        let Some(asked) = parse(header) else {
            return false;
        };
        self.hosts.iter().any(|allowed| {
            allowed.name == asked.name
                && match allowed.port {
                    Some(port) => asked.port == Some(port),
                    None => true,
                }
        })
    }

    /// Every allowed entry as text, loopback names first.
    pub fn entries(&self) -> Vec<String> {
        self.hosts.iter().map(Host::to_string).collect()
    }

    /// The names the operator added, as given.
    pub fn extra(&self) -> &[String] {
        &self.extra
    }
}

/// The origin clients reach a listener at, as configured: a scheme, a
/// host and an optional port. Made by [`public_address`], which checks the
/// text it is given. No product built on these crates reads a public
/// address from a request's `Host` header, which a caller can forge; it
/// comes from configuration instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicAddress {
    scheme: &'static str,
    host: String,
    port: Option<u16>,
}

impl PublicAddress {
    /// The absolute URL of `path` at this address. `path` is used as
    /// given, and is expected to start with `/`.
    pub fn url(&self, path: &str) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        match self.port {
            Some(port) => format!("{}://{host}:{port}{path}", self.scheme),
            None => format!("{}://{host}{path}", self.scheme),
        }
    }
}

/// Checks a configured public address: it must be an `https` address
/// with a host name or IP address and an optional port, and no path,
/// query or fragment. Plain `http` is allowed only for a loopback host,
/// such as `localhost`, `127.0.0.1` or `[::1]`. A refusal names
/// `setting`, so the caller says which setting held the bad text.
pub fn public_address(setting: &'static str, text: &str) -> Result<PublicAddress, SettingError> {
    let refused = |rule: String| SettingError::new(setting, rule);
    let Some((scheme, rest)) = text.split_once("://") else {
        return Err(refused(format!(
            "must be an https address with a host name and no path, \
             query or fragment (such as https://kkt.example), not {text:?}"
        )));
    };
    let scheme: &'static str = match scheme.to_ascii_lowercase().as_str() {
        "https" => "https",
        "http" => "http",
        _ => {
            return Err(refused(format!(
                "must be an https address with a host name and no path, \
                 query or fragment (such as https://kkt.example), not {text:?}"
            )));
        }
    };
    if rest.is_empty()
        || rest
            .bytes()
            .any(|b| b"/@?#".contains(&b) || b.is_ascii_whitespace())
    {
        return Err(refused(format!(
            "must name only a host with an optional port, with no path, \
             query or fragment, not {text:?}"
        )));
    }
    if !rest.starts_with('[') && rest.matches(':').count() > 1 {
        return Err(refused(format!(
            "must name only a host with an optional port, with no path, \
             query or fragment, not {text:?}"
        )));
    }
    // The host must be one a URL names, in the form a URL writes it.
    // `url` parses the text privately — no `url` type or error leaves
    // this crate — and the configured host, with ASCII letters folded
    // to lower case (and without its IPv6 brackets), must equal the
    // host the parser gives back. ASCII-only folding, never Unicode:
    // a letter such as `K`, which Unicode folds to `k`, must not be
    // made equal to the ASCII host it resembles, so the refusal can
    // name that host as the form to write.
    // So an IPv4 address in another spelling (`0x7f.1`, `127.1`), a
    // name the parser would write differently, and a name with
    // non-ASCII letters are all refused, and the refusal says the form
    // to write — for a non-ASCII name, its `xn--` form. The `Host`
    // header's own parser below is unchanged.
    let configured = if let Some(bracketed) = rest.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or(bracketed)
    } else {
        rest.split(':').next().unwrap_or(rest)
    }
    .to_ascii_lowercase();
    let parsed = url::Url::parse(text).map_err(|_| {
        refused(format!(
            "must be a host name or IP address with an optional port \
             (such as kkt.example or [::1]:8443), not {text:?}"
        ))
    })?;
    let Some(canonical) = parsed.host_str() else {
        return Err(refused(format!(
            "must be a host name or IP address with an optional port \
             (such as kkt.example or [::1]:8443), not {text:?}"
        )));
    };
    let canonical_name = canonical
        .strip_prefix('[')
        .and_then(|name| name.strip_suffix(']'))
        .unwrap_or(canonical);
    if configured != canonical_name {
        return Err(refused(format!(
            "must name its host in the form a URL writes it: \
             write {canonical:?} instead of {configured:?}, not {text:?}"
        )));
    }
    let Some(host) = parse(rest) else {
        return Err(refused(format!(
            "must be a host name or IP address with an optional port \
             (such as kkt.example or [::1]:8443), not {text:?}"
        )));
    };
    let loopback = match parsed.host() {
        Some(url::Host::Domain(domain)) => domain == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if scheme == "http" && !loopback {
        return Err(refused(format!(
            "must be an https address, not {text:?}: plain http is \
             allowed only for a loopback host"
        )));
    }
    Ok(PublicAddress {
        scheme,
        host: host.name,
        port: host.port,
    })
}

/// True if `header`, a `Host` header value, names this machine's loopback
/// interface (one of `ALWAYS_ALLOWED_HOSTS`), on any port.
pub fn is_loopback(header: &str) -> bool {
    parse(header).is_some_and(|asked| {
        ALWAYS_ALLOWED_HOSTS
            .iter()
            .any(|name| parse(name).is_some_and(|loopback| loopback.name == asked.name))
    })
}

/// A host name or IP address, lowercased and without IPv6 brackets, with an
/// optional port.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Host {
    name: String,
    port: Option<u16>,
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let is_ipv6 = self.name.contains(':');
        match (is_ipv6, self.port) {
            (true, Some(port)) => write!(f, "[{}]:{port}", self.name),
            (false, Some(port)) => write!(f, "{}:{port}", self.name),
            (_, None) => write!(f, "{}", self.name),
        }
    }
}

/// Reads `name`, `name:port`, an IPv6 address, or `[ipv6]:port`. Returns
/// `None` for anything else, including schemes, paths and wildcards.
fn parse(text: &str) -> Option<Host> {
    let text = text.to_ascii_lowercase();
    if let Some(rest) = text.strip_prefix('[') {
        let (address, after) = rest.split_once(']')?;
        address.parse::<Ipv6Addr>().ok()?;
        let port = match after {
            "" => None,
            _ => Some(parse_port(after.strip_prefix(':')?)?),
        };
        return Some(Host {
            name: address.to_string(),
            port,
        });
    }
    if text.parse::<Ipv6Addr>().is_ok() {
        return Some(Host {
            name: text,
            port: None,
        });
    }
    let (name, port) = match text.split_once(':') {
        Some((name, port)) => (name, Some(parse_port(port)?)),
        None => (text.as_str(), None),
    };
    let is_name = name
        .split('.')
        .all(|label| !label.is_empty() && label.bytes().all(is_name_byte));
    is_name.then(|| Host {
        name: name.to_string(),
        port,
    })
}

fn parse_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// Where a server listens when neither a flag nor the config file says.
pub const DEFAULT_BIND: SocketAddr = SocketAddr::V4(std::net::SocketAddrV4::new(
    std::net::Ipv4Addr::LOCALHOST,
    7420,
));
/// Whether `bind` may be a non-loopback address when nothing says.
pub const DEFAULT_ALLOW_ANY_BIND: bool = false;

/// Checks the listen address. Only loopback addresses are allowed unless
/// `allow_any_bind` is set: the server is meant for one machine, and a
/// container needs to listen on its own network interface. `has_key` says
/// whether an access key guards the server; any other address needs one.
pub fn check_bind(
    addr: SocketAddr,
    allow_any_bind: bool,
    has_key: bool,
) -> Result<(), SettingError> {
    if addr.ip().is_loopback() {
        return Ok(());
    }
    if !allow_any_bind {
        return Err(SettingError::new(
            "bind",
            format!(
                "must be a loopback address (such as 127.0.0.1), not {addr}, \
                 unless allow_any_bind is set"
            ),
        ));
    }
    if !has_key {
        return Err(SettingError::new(
            "allow_any_bind",
            "needs an access key: it cannot be used with no_access_key",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::SettingError as Refused;

    #[test]
    fn a_setting_error_says_the_setting_then_why() {
        let error = Refused::new("allow_host", "must be a host name, not \"a b\"");
        assert_eq!(
            error.to_string(),
            "allow_host must be a host name, not \"a b\""
        );
    }

    use super::*;

    fn hosts(extra: &[&str]) -> AllowedHosts {
        let extra: Vec<String> = extra.iter().map(|s| s.to_string()).collect();
        AllowedHosts::new(&extra).expect("valid hosts")
    }

    #[test]
    fn loopback_names_are_always_allowed_on_any_port() {
        let h = hosts(&[]);
        for header in [
            "localhost",
            "localhost:7420",
            "127.0.0.1:1",
            "[::1]:7420",
            "[::1]",
            "LOCALHOST:7420",
        ] {
            assert!(h.allows(header), "{header}");
        }
        assert!(!h.allows("host.docker.internal:7420"));
        assert!(!h.allows("evil.example"));
    }

    #[test]
    fn added_names_are_allowed() {
        let h = hosts(&["host.docker.internal", "Box.Tail1234.TS.net"]);
        assert!(h.allows("host.docker.internal:7420"));
        assert!(h.allows("host.docker.internal"));
        assert!(h.allows("box.tail1234.ts.net"));
        assert!(!h.allows("docker.internal"));
        assert!(!h.allows("evil.host.docker.internal"));
    }

    #[test]
    fn a_port_in_an_entry_must_match() {
        let h = hosts(&["kkt.example:443", "[fd7a::1]:7420"]);
        assert!(h.allows("kkt.example:443"));
        assert!(!h.allows("kkt.example:8443"));
        assert!(!h.allows("kkt.example"));
        assert!(h.allows("[FD7A::1]:7420"));
        assert!(!h.allows("[fd7a::1]:7421"));
    }

    #[test]
    fn malformed_headers_are_refused() {
        let h = hosts(&[]);
        for header in [
            "",
            "localhost:",
            "localhost:abc",
            "localhost:99999",
            "localhost/x",
            "[::1",
            "localhost:7420:1",
            " localhost",
        ] {
            assert!(!h.allows(header), "{header:?}");
        }
    }

    #[test]
    fn bad_entries_are_refused_naming_the_setting() {
        for bad in [
            "",
            "*",
            "*.example",
            "http://host.docker.internal",
            "host.docker.internal/",
            "a..b",
            "host:",
            "host:port",
            "[not-ipv6]",
            "two words",
        ] {
            let err = AllowedHosts::new(&[bad.to_string()]).expect_err(bad);
            assert_eq!(err.name, "allow_host", "{bad:?}");
        }
    }

    #[test]
    fn any_accepts_every_host() {
        let h = AllowedHosts::any();
        for header in ["evil.example", "192.168.1.20:3013", "", "not a host"] {
            assert!(h.allows(header), "{header:?}");
        }
        assert!(!hosts(&[]).allows("evil.example"));
    }

    #[test]
    fn entries_list_loopback_then_added_names() {
        let h = hosts(&["Host.Docker.Internal", "[fd7a::1]:7420", "x.example:8"]);
        assert_eq!(
            h.entries(),
            [
                "localhost",
                "127.0.0.1",
                "::1",
                "host.docker.internal",
                "[fd7a::1]:7420",
                "x.example:8"
            ]
        );
        assert_eq!(
            h.extra(),
            ["Host.Docker.Internal", "[fd7a::1]:7420", "x.example:8"]
        );
    }

    #[test]
    fn loopback_names_are_told_apart() {
        for header in [
            "localhost",
            "LOCALHOST:7420",
            "127.0.0.1:7420",
            "[::1]:7420",
            "::1",
        ] {
            assert!(is_loopback(header), "{header}");
        }
        for header in [
            "host.docker.internal:7420",
            "my-mac.tail1234.ts.net",
            "127.0.0.2",
            "localhost.evil.example",
            "localhost:abc",
            "",
        ] {
            assert!(!is_loopback(header), "{header}");
        }
    }

    #[test]
    fn a_public_address_builds_urls_at_its_origin() {
        let address =
            public_address("public_address", "https://kkt.example").expect("valid public address");
        assert_eq!(address.url("/mcp"), "https://kkt.example/mcp");
        assert_eq!(
            address.url("/.well-known/oauth-protected-resource"),
            "https://kkt.example/.well-known/oauth-protected-resource"
        );
        let addressed = public_address("public_address", "HTTPS://Kkt.Example:8443")
            .expect("valid public address");
        assert_eq!(
            addressed.url("/callback"),
            "https://kkt.example:8443/callback"
        );
        let v6 =
            public_address("public_address", "https://[::1]:8443").expect("valid public address");
        assert_eq!(v6.url("/mcp"), "https://[::1]:8443/mcp");
    }

    #[test]
    fn plain_http_is_allowed_only_for_a_loopback_public_address() {
        for text in [
            "http://localhost",
            "http://localhost:7420",
            "http://127.0.0.1:7420",
            "http://[::1]:7420",
        ] {
            let address = public_address("public_address", text).expect("loopback http");
            assert!(address.url("/mcp").starts_with("http://"), "{text}");
        }
        let err = public_address("public_address", "http://kkt.example")
            .expect_err("http beyond loopback is refused");
        assert_eq!(err.name, "public_address");
    }

    #[test]
    fn a_public_address_without_a_host_or_with_more_than_an_origin_is_refused() {
        for bad in [
            "",
            "kkt.example",
            "https://",
            "https://:8443",
            "ftp://kkt.example",
            "https://kkt.example/",
            "https://kkt.example/mcp",
            "https://kkt.example?next=/mcp",
            "https://kkt.example#top",
            "https://user@kkt.example",
            "https://kkt.example:abc",
            "https://kkt.example:",
            "https://::1",
            "https://two words.example",
        ] {
            let err = public_address("mcp_public_address", bad)
                .expect_err("a public address is only an origin");
            assert_eq!(err.name, "mcp_public_address", "{bad:?}");
        }
    }

    #[test]
    fn a_numeric_public_host_must_be_an_ipv4_address() {
        for bad in ["https://999.999.999.999", "https://999.999.999.999:8443"] {
            let err = public_address("mcp_public_address", bad)
                .expect_err("a numeric host that is no IPv4 address");
            assert_eq!(err.name, "mcp_public_address", "{bad:?}");
        }
        let valid = public_address("mcp_public_address", "https://192.0.2.1:8443")
            .expect("an IPv4 public address");
        assert_eq!(valid.url("/mcp"), "https://192.0.2.1:8443/mcp");
        // The `Host` header's own check is unchanged: it still takes
        // the numeric text as a host name, as it did before.
        assert!(hosts(&["999.999.999.999"]).allows("999.999.999.999"));
    }

    #[test]
    fn a_public_host_with_a_numeric_final_label_is_refused() {
        for bad in [
            "https://kkt.1",
            "https://kkt.09",
            "https://kkt.0x1",
            "https://0x100.1",
            "https://kkt.1:8443",
        ] {
            let err = public_address("mcp_public_address", bad)
                .expect_err("a name ending in a number is no URL host");
            assert_eq!(err.name, "mcp_public_address", "{bad:?}");
        }
    }

    #[test]
    fn an_ipv4_public_host_in_another_spelling_is_refused_with_the_form_to_write() {
        for bad in ["https://0x7f.1", "https://127.1", "http://0x7f.1"] {
            let err = public_address("mcp_public_address", bad)
                .expect_err("an IPv4 address in another spelling");
            assert_eq!(err.name, "mcp_public_address", "{bad:?}");
            assert!(err.rule.contains("\"127.0.0.1\""), "{bad:?}: {}", err.rule);
        }
    }

    #[test]
    fn a_public_host_a_url_writes_differently_is_refused_with_that_form() {
        // A malformed punycode label.
        let err = public_address("mcp_public_address", "https://xn--a.example")
            .expect_err("a malformed punycode label");
        assert_eq!(err.name, "mcp_public_address");
        // A name with non-ASCII letters: the refusal gives its `xn--`
        // form, which is the form to configure.
        let err = public_address("mcp_public_address", "https://münchen.example")
            .expect_err("a non-ASCII host name");
        assert_eq!(err.name, "mcp_public_address");
        assert!(err.rule.contains("xn--mnchen-3ya.example"), "{}", err.rule);
        // A letter Unicode would fold to an ASCII one is not folded
        // here: the Kelvin sign is refused, and the refusal names the
        // ASCII host it resembles as the form to write.
        let err = public_address("mcp_public_address", "https://Kkt.example")
            .expect_err("the Kelvin sign is no ASCII letter");
        assert_eq!(err.name, "mcp_public_address");
        assert!(err.rule.contains("\"kkt.example\""), "{}", err.rule);
        // The `xn--` form itself is a good host.
        let valid = public_address("mcp_public_address", "https://xn--mnchen-3ya.example")
            .expect("the ASCII form");
        assert_eq!(valid.url("/mcp"), "https://xn--mnchen-3ya.example/mcp");
    }

    #[test]
    fn every_accepted_public_address_url_parses_back_to_the_same_origin() {
        for text in [
            "https://kkt.example",
            "https://kkt.example:8443",
            "https://192.0.2.1:8443",
            "https://[::1]:8443",
            "http://localhost:7420",
            "http://127.0.0.1",
        ] {
            let address = public_address("mcp_public_address", text).expect("a public address");
            let built = url::Url::parse(&address.url("/x")).expect("a URL");
            let configured = url::Url::parse(&format!("{text}/x")).expect("a URL");
            assert_eq!(built.origin(), configured.origin(), "{text}");
            assert_eq!(built.path(), "/x", "{text}");
        }
    }

    #[test]
    fn only_loopback_addresses_may_be_bound() {
        let local: SocketAddr = "127.0.0.1:7420".parse().expect("addr");
        let local6: SocketAddr = "[::1]:7420".parse().expect("addr");
        let any: SocketAddr = "0.0.0.0:7420".parse().expect("addr");
        assert_eq!(check_bind(local, false, true), Ok(()));
        assert_eq!(check_bind(local6, false, false), Ok(()));
        let err = check_bind(any, false, true).expect_err("refused");
        assert_eq!(err.name, "bind");
    }

    #[test]
    fn any_address_may_be_bound_only_when_allowed_and_keyed() {
        let any: SocketAddr = "0.0.0.0:7420".parse().expect("addr");
        assert_eq!(check_bind(any, true, true), Ok(()));
        let err = check_bind(any, true, false).expect_err("refused");
        assert_eq!(err.name, "allow_any_bind");
    }
}
