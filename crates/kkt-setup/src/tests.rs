use super::*;
use std::path::{Path, PathBuf};

const FILE: &str = "/home/sam/.config/kkt/setup.toml";

fn record(mode: Mode) -> Record {
    Record {
        mode,
        written_by: "0.4.0".into(),
        url: "https://kkt.tail1234.ts.net/mcp".into(),
        key_file: Some("/home/sam/.config/kkt/docker-access-key".into()),
        clients: None,
    }
}

fn docker() -> Mode {
    Mode::Docker(DockerSetup {
        folder: "/home/sam/.local/share/kashkeshet/docker".into(),
        tailscale: true,
        hostname: Some("kkt-1".into()),
        tailnet: Some("tail1234.ts.net".into()),
    })
}

fn parse(text: &str) -> Result<Record, String> {
    Record::parse(text, Path::new(FILE)).map_err(|e| e.to_string())
}

#[test]
fn a_docker_record_is_written_as_documented_and_read_back() {
    let r = record(docker());
    let text = r.render().expect("render");
    assert_eq!(
        text,
        "format = 1\n\
         mode = \"docker\"\n\
         written_by = \"0.4.0\"\n\
         url = \"https://kkt.tail1234.ts.net/mcp\"\n\
         key_file = \"/home/sam/.config/kkt/docker-access-key\"\n\
         \n\
         [docker]\n\
         folder = \"/home/sam/.local/share/kashkeshet/docker\"\n\
         tailscale = true\n\
         hostname = \"kkt-1\"\n\
         tailnet = \"tail1234.ts.net\"\n"
    );
    assert_eq!(parse(&text), Ok(r));
}

#[test]
fn every_mode_reads_back_as_written() {
    let bare_docker = Mode::Docker(DockerSetup {
        folder: "/srv/kkt".into(),
        tailscale: false,
        hostname: None,
        tailnet: None,
    });
    for mode in [
        Mode::Service { tailscale: false },
        Mode::Service { tailscale: true },
        bare_docker,
        Mode::Client,
    ] {
        for key_file in [None, Some("/k".into())] {
            let r = Record {
                key_file,
                ..record(mode.clone())
            };
            assert_eq!(parse(&r.render().expect("render")), Ok(r));
        }
    }
}

#[test]
fn bad_records_are_refused_naming_the_file_and_the_problem() {
    let base = "written_by = \"0.4.0\"\nurl = \"http://127.0.0.1:7420/mcp\"\n";
    let cases = [
        ("format = 2\nmode = \"client\"\n", "has format 2"),
        ("format = 1\nmode = \"cloud\"\n", "unknown mode \"cloud\""),
        (
            "format = 1\nmode = \"docker\"\n",
            "needs a [docker] table and no [service] table",
        ),
        (
            "format = 1\nmode = \"client\"\n[service]\ntailscale = false\n",
            "has no [service] or [docker] table",
        ),
        (
            "format = 1\nmode = \"client\"\nkey_file = \"keys/k\"\n",
            "relative path keys/k",
        ),
        (
            "format = 1\nmode = \"client\"\ncolour = \"blue\"\n",
            "is not valid",
        ),
    ];
    for (start, expected) in cases {
        // Keys before any table, so `base` is not read as part of one.
        let text = match start.split_once('[') {
            Some((top, tables)) => format!("{top}{base}[{tables}"),
            None => format!("{start}{base}"),
        };
        let error = parse(&text).expect_err(&text);
        assert!(error.contains(FILE), "{error}");
        assert!(error.contains(expected), "{error}");
    }
}

/// A record from before `[clients]` existed reads as it always did.
#[test]
fn a_record_from_before_clients_could_be_switched_still_loads() {
    let text = "format = 1\nmode = \"service\"\nwritten_by = \"0.4.0\"\n\
                url = \"http://127.0.0.1:7420/mcp\"\nkey_file = \"/k\"\n\
                [service]\ntailscale = false\n";
    let r = parse(text).expect("old record");
    assert_eq!(r.clients, None);
    assert_eq!(r.for_clients(), r.own_server());
    assert_eq!(r.for_clients().url, "http://127.0.0.1:7420/mcp");
}

#[test]
fn a_server_record_with_switched_clients_is_written_as_documented_and_read_back() {
    let r = Record {
        clients: Some(Server {
            url: "https://other.example/mcp".into(),
            key_file: Some("/home/sam/.config/kkt/client-access-key-ab12cd".into()),
        }),
        ..record(Mode::Service { tailscale: false })
    };
    let text = r.render().expect("render");
    assert!(
        text.ends_with(
            "[clients]\n\
             url = \"https://other.example/mcp\"\n\
             key_file = \"/home/sam/.config/kkt/client-access-key-ab12cd\"\n"
        ),
        "{text}"
    );
    let read = parse(&text).expect("read back");
    assert_eq!(read, r);
    assert_eq!(read.for_clients().url, "https://other.example/mcp");
    assert_eq!(read.own_server().url, "https://kkt.tail1234.ts.net/mcp");
    // With no key, the table has only the address.
    let keyless = Record {
        clients: Some(Server {
            url: "https://other.example/mcp".into(),
            key_file: None,
        }),
        ..record(docker())
    };
    assert_eq!(parse(&keyless.render().expect("render")), Ok(keyless));
}

#[test]
fn a_clients_table_is_refused_on_a_client_machine_or_with_a_relative_key() {
    let client = "format = 1\nmode = \"client\"\nwritten_by = \"0.4.0\"\n\
                  url = \"http://a/mcp\"\n[clients]\nurl = \"http://b/mcp\"\n";
    let error = parse(client).expect_err("client with [clients]");
    assert!(error.contains(FILE), "{error}");
    assert!(
        error.contains("only for a machine that runs a server"),
        "{error}"
    );
    let relative = "format = 1\nmode = \"service\"\nwritten_by = \"0.4.0\"\n\
                    url = \"http://a/mcp\"\n[service]\ntailscale = false\n\
                    [clients]\nurl = \"http://b/mcp\"\nkey_file = \"keys/k\"\n";
    let error = parse(relative).expect_err("relative key");
    assert!(error.contains("relative path keys/k"), "{error}");
}

#[test]
fn switching_keeps_a_local_server_as_it_was() {
    let other = Server {
        url: "https://other.example/mcp".into(),
        key_file: Some("/keys/other".into()),
    };
    let service = record(Mode::Service { tailscale: false });
    let switched = service.switched(other.clone(), "9.9.9");
    assert_eq!(
        switched,
        Record {
            clients: Some(other.clone()),
            ..service.clone()
        },
        "the server, and the version `kkt upgrade` reads for it, are kept"
    );
    // Back to the local server's address: the table goes.
    let back = switched.switched(
        Server {
            url: service.url.clone(),
            key_file: None,
        },
        "9.9.9",
    );
    assert_eq!(back, service);
    // A client machine's record becomes the new server's.
    let client = record(Mode::Client).switched(other.clone(), "9.9.9");
    assert_eq!(
        client,
        Record {
            mode: Mode::Client,
            written_by: "9.9.9".into(),
            url: other.url,
            key_file: other.key_file,
            clients: None,
        }
    );
}

#[test]
fn the_record_lives_in_the_config_directory() {
    let dir = Path::new("/home/sam/.config/kkt");
    assert_eq!(record_path(dir), PathBuf::from(FILE));
    assert_eq!(
        unfinished_path(dir),
        PathBuf::from("/home/sam/.config/kkt/setup-unfinished.toml")
    );
}

#[test]
fn with_no_one_to_ask_a_question_names_its_flag() {
    let q = Question {
        text: "What is this machine for?",
        topic: "what this machine is for",
        flag: "--mode",
        default: None,
    };
    assert_eq!(
        unanswered(q).to_string(),
        "no terminal to ask what this machine is for; pass --mode"
    );
}

#[test]
fn an_unfinished_setup_reads_back_as_written() {
    let begun = Unfinished {
        purpose: Purpose::Docker,
        tailscale: true,
        allow_hosts: vec!["host.docker.internal".into()],
        clients: vec![kkt_llm_agent_config::Client::Codex],
        tailscale_login: Some(TailscaleLogin {
            hostname: "kkt-work".into(),
            auth_key_file: Some("/home/sam/tailscale-key".into()),
        }),
        record: None,
    };
    let text = begun.render().expect("render");
    assert_eq!(
        text,
        "mode = \"docker\"\n\
         tailscale = true\n\
         allow_hosts = [\"host.docker.internal\"]\n\
         clients = [\"codex\"]\n\
         ts_hostname = \"kkt-work\"\n\
         ts_authkey_file = \"/home/sam/tailscale-key\"\n"
    );
    assert_eq!(
        Unfinished::parse(&text, Path::new(FILE)).map_err(|e| e.to_string()),
        Ok(begun.clone())
    );
    let installed = Unfinished {
        record: Some(record(docker())),
        ..begun
    };
    let text = installed.render().expect("render");
    assert!(text.contains("\n[record]\nformat = 1\n"), "{text}");
    assert_eq!(
        Unfinished::parse(&text, Path::new(FILE)).map_err(|e| e.to_string()),
        Ok(installed)
    );
}

#[test]
fn bad_unfinished_setups_are_refused_naming_the_file_and_the_problem() {
    let cases = [
        ("allow_hosts = []\n", "is not valid"),
        (
            "mode = \"client\"\ntailscale = false\nallow_hosts = []\nclients = []\n",
            "expected docker or service",
        ),
        (
            "mode = \"docker\"\ntailscale = false\nallow_hosts = []\nclients = [\"emacs\"]\n",
            "unknown client \"emacs\"",
        ),
        (
            "mode = \"docker\"\ntailscale = true\nallow_hosts = []\nclients = []\n",
            "has no ts_hostname",
        ),
        (
            "mode = \"service\"\ntailscale = true\nallow_hosts = []\nclients = []\n\
             ts_hostname = \"kkt\"\n",
            "only for Docker over Tailscale",
        ),
        (
            "mode = \"docker\"\ntailscale = true\nallow_hosts = []\nclients = []\n\
             ts_hostname = \"kkt\"\nts_authkey_file = \"tailscale-key\"\n",
            "relative path tailscale-key",
        ),
    ];
    for (text, expected) in cases {
        let error = Unfinished::parse(text, Path::new(FILE))
            .expect_err(text)
            .to_string();
        assert!(error.contains(FILE), "{error}");
        assert!(error.contains(expected), "{error}");
    }
}

mod flow {
    use super::super::*;
    use kkt_llm_agent_config::Client;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};

    /// An answer a scripted person gives.
    enum Reply {
        Enter,
        Choose(usize),
        Confirm(bool),
        Text(&'static str),
    }

    /// Answers from a script, and keeps the flags of the questions asked
    /// and everything told.
    #[derive(Default)]
    struct Script {
        /// Whether there is a terminal: true with scripted replies.
        interactive: bool,
        replies: RefCell<VecDeque<Reply>>,
        asked: RefCell<Vec<String>>,
        defaults: RefCell<Vec<Option<bool>>>,
        told: RefCell<Vec<String>>,
    }

    impl Script {
        fn with(replies: Vec<Reply>) -> Script {
            Script {
                interactive: true,
                replies: RefCell::new(replies.into()),
                ..Script::default()
            }
        }

        /// Keeps the question's flag, or its text if it has none.
        fn next(&self, question: Question) -> Reply {
            let asked = match question.flag {
                "" => question.text,
                flag => flag,
            };
            self.asked.borrow_mut().push(asked.to_string());
            self.defaults.borrow_mut().push(question.default);
            self.replies
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| panic!("no scripted reply for: {}", question.text))
        }
    }

    impl Ask for Script {
        fn interactive(&self) -> bool {
            self.interactive
        }
        fn choose(
            &self,
            question: Question,
            options: &[&str],
            default: usize,
        ) -> Result<usize, AskError> {
            assert_eq!(Purpose::ALL[default], Purpose::Docker);
            match self.next(question) {
                Reply::Enter => Ok(default),
                Reply::Choose(i) if i < options.len() => Ok(i),
                _ => panic!("expected a choice for {}", question.text),
            }
        }
        fn confirm(&self, question: Question) -> Result<bool, AskError> {
            assert!(
                question.default.is_some(),
                "no default for {}",
                question.text
            );
            match self.next(question) {
                Reply::Enter => Ok(question.default.expect("default")),
                Reply::Confirm(yes) => Ok(yes),
                _ => panic!("expected yes or no for {}", question.text),
            }
        }
        fn text(&self, question: Question, default: &str) -> Result<String, AskError> {
            match self.next(question) {
                Reply::Enter => Ok(default.to_string()),
                Reply::Text(text) => Ok(if text.trim().is_empty() {
                    default
                } else {
                    text
                }
                .to_string()),
                _ => panic!("expected text for {}", question.text),
            }
        }
        fn tell(&self, text: &str) {
            self.told.borrow_mut().push(text.to_string());
        }
    }

    /// Steps that record what was done, in order, and fail where told.
    #[derive(Default)]
    struct Fake {
        done: RefCell<Vec<String>>,
        clients: Vec<Client>,
        client_urls: Vec<(Client, &'static str)>,
        fail_install: bool,
        fail_connect: Option<Client>,
        /// A client whose permission rules cannot be written.
        fail_allow: Option<Client>,
        fail_doctor: bool,
        /// Addresses where no server answers.
        bad_addresses: Vec<&'static str>,
        /// Addresses whose check finds the problem given, as words of the
        /// program's checks.
        address_problems: Vec<(&'static str, &'static str)>,
        /// Keys the server refuses, as [`shown`] shows them.
        bad_keys: Vec<String>,
        /// An address whose server passes the first check and then stops
        /// answering, so every later check of it fails.
        flaky: Option<&'static str>,
        /// The read-only checks made, in order.
        checked: RefCell<Vec<String>>,
        /// Steps that fail once each time they are listed, such as
        /// `doctor`, then work: as with a server that is slow to answer.
        fail_once: RefCell<Vec<&'static str>>,
        /// The note of a server installed but not recorded.
        unfinished: RefCell<Option<Unfinished>>,
        /// The names admin keys were asked for with, in order.
        admin_names: RefCell<Vec<String>>,
        /// A server installed with no record or note, or what could not be
        /// read from one.
        unrecorded: Option<Result<Unrecorded, String>>,
        /// The setup record there is to begin with, or what could not be
        /// read from it.
        earlier: Option<Result<Record, String>>,
        /// https addresses where nothing listens or nothing speaks TLS.
        no_https: Vec<&'static str>,
        /// https addresses where nothing answers at all, as when the
        /// request times out.
        unanswered: Vec<&'static str>,
        /// The clients with a kkt entry now.
        connected: Vec<Client>,
        /// Lane folders whose files are wrong.
        bad_lanes: Vec<&'static str>,
    }

    impl Fake {
        fn did(&self, what: String) {
            self.done.borrow_mut().push(what);
        }
        fn done(&self) -> Vec<String> {
            self.done.borrow().clone()
        }
        fn recorded(&self) -> bool {
            self.done().iter().any(|d| d.starts_with("record"))
        }
        fn checked(&self) -> Vec<String> {
            self.checked.borrow().clone()
        }
        /// Whether `step` fails this time, using up one listed failure.
        fn fails_once(&self, step: &str) -> bool {
            let mut fail = self.fail_once.borrow_mut();
            match fail.iter().position(|s| *s == step) {
                Some(i) => {
                    fail.remove(i);
                    true
                }
                None => false,
            }
        }
    }

    /// How the fake shows a key it checks.
    fn shown(key: &ClientKey) -> String {
        match key {
            ClientKey::None => "none".into(),
            ClientKey::File(path) => format!("file {}", path.display()),
            ClientKey::Typed(key) => format!("typed {key}"),
        }
    }

    impl Steps for Fake {
        fn docker_data_notice(&self) -> Option<String> {
            None
        }

        fn install_service(
            &self,
            tailscale: bool,
            allow_hosts: &[String],
        ) -> Result<Installed, StepError> {
            (|| -> Result<Installed, String> {
                self.did(format!(
                    "install service tailscale={tailscale}{}",
                    hosts(allow_hosts)
                ));
                if self.fail_install || self.fails_once("install") {
                    return Err("launchctl failed".into());
                }
                Ok(Installed {
                    url: "http://127.0.0.1:7420/mcp".into(),
                    key_file: Some("/home/sam/.config/kkt/access-key".into()),
                })
            })()
            .map_err(|said| StepError(said.into()))
        }
        fn install_docker(
            &self,
            login: Option<&TailscaleLogin>,
            allow_hosts: &[String],
        ) -> Result<(Installed, DockerSetup), StepError> {
            (|| -> Result<(Installed, DockerSetup), String> {
                // The Tailscale name and auth key file are shown when they are
                // not the defaults.
                let login_shown = match login {
                    Some(login) => {
                        let mut shown = String::new();
                        if login.hostname != flow::DEFAULT_TS_HOSTNAME {
                            shown.push_str(&format!(" hostname={}", login.hostname));
                        }
                        if let Some(file) = &login.auth_key_file {
                            shown.push_str(&format!(" authkey={}", file.display()));
                        }
                        shown
                    }
                    None => String::new(),
                };
                let tailscale = login.is_some();
                self.did(format!(
                    "install docker tailscale={tailscale}{login_shown}{}",
                    hosts(allow_hosts)
                ));
                if self.fail_install || self.fails_once("install") {
                    return Err("could not write /home/sam/.config/kkt/docker-access-key".into());
                }
                Ok((
                    Installed {
                        url: "https://kkt.tail1234.ts.net/mcp".into(),
                        key_file: Some("/home/sam/.config/kkt/docker-access-key".into()),
                    },
                    DockerSetup {
                        folder: "/home/sam/.local/share/kashkeshet/docker".into(),
                        tailscale,
                        hostname: Some("kkt".into()),
                        tailnet: Some("tail1234.ts.net".into()),
                    },
                ))
            })()
            .map_err(|said| StepError(said.into()))
        }
        fn stage_key(&self, key: &str) -> Result<PathBuf, StepError> {
            {
                let done: Result<PathBuf, String> = {
                    self.did(format!("stage key {key}"));
                    Ok("/home/sam/.config/kkt/client-access-key.partial".into())
                };
                done
            }
            .map_err(|said| StepError(said.into()))
        }
        fn keep_key(&self, _: &Path, url: &str) -> Result<PathBuf, StepError> {
            {
                let done: Result<PathBuf, String> = {
                    self.did(format!("keep key for {url}"));
                    Ok("/home/sam/.config/kkt/client-access-key-abc".into())
                };
                done
            }
            .map_err(|said| StepError(said.into()))
        }
        fn discard_key(&self, _: &Path) -> Result<(), StepError> {
            {
                let done: Result<(), String> = {
                    self.did("discard key".into());
                    Ok(())
                };
                done
            }
            .map_err(|said| StepError(said.into()))
        }
        fn detect_clients(&self) -> Vec<Client> {
            self.clients.clone()
        }
        fn allow_kkt(&self, client: Client) -> Result<String, StepError> {
            {
                let done: Result<String, String> = {
                    assert!(client.can_allow_kkt(), "{}", client.name());
                    self.did(format!("allow kkt in {}", client.name()));
                    match self.fail_allow {
                        Some(failing) if failing == client => Err("bad settings file".into()),
                        _ => Ok(format!("allowed kkt in {}", client.name())),
                    }
                };
                done
            }
            .map_err(|said| StepError(said.into()))
        }
        fn doctor(&self, _: &Record) -> Result<String, StepError> {
            {
                let done: Result<String, String> = {
                    self.did("doctor".into());
                    if self.fail_doctor || self.fails_once("doctor") {
                        Err("problem: key rejected".into())
                    } else {
                        Ok("ok: all checks".into())
                    }
                };
                done
            }
            .map_err(|said| StepError(said.into()))
        }
        fn unfinished(&self) -> Result<Option<Unfinished>, StepError> {
            {
                let done: Result<Option<Unfinished>, String> =
                    { Ok(self.unfinished.borrow().clone()) };
                done
            }
            .map_err(|said| StepError(said.into()))
        }
        fn save_unfinished(&self, unfinished: &Unfinished) -> Result<(), StepError> {
            if self.fails_once("note") {
                return Err(StepError("could not write the note".into()));
            }
            {
                let done: Result<(), String> = {
                    let clients: Vec<_> = unfinished.clients.iter().map(|c| c.name()).collect();
                    let installed = match &unfinished.record {
                        Some(record) => format!("installed {}", record.url),
                        None => "begun".to_string(),
                    };
                    self.did(format!(
                        "note unfinished {} {installed}{}",
                        unfinished.purpose.name(),
                        match clients.as_slice() {
                            [] => String::new(),
                            names => format!(" clients={}", names.join(",")),
                        }
                    ));
                    *self.unfinished.borrow_mut() = Some(unfinished.clone());
                    Ok(())
                };
                done
            }
            .map_err(|said| StepError(said.into()))
        }
        fn forget_unfinished(&self) -> Result<(), StepError> {
            {
                let done: Result<(), String> = {
                    self.did("forget unfinished".into());
                    *self.unfinished.borrow_mut() = None;
                    Ok(())
                };
                done
            }
            .map_err(|said| StepError(said.into()))
        }
        fn add_admin_key(
            &self,
            record: &Record,
            name: &kkt_names::AdminName,
        ) -> Result<PathBuf, StepError> {
            (|| -> Result<PathBuf, String> {
                self.did(format!("admin key for {}", record.mode.name()));
                self.admin_names.borrow_mut().push(name.to_string());
                if self.fails_once("admin key") {
                    return Err("kkt did not answer".into());
                }
                Ok("/home/sam/.config/kkt/admin-key".into())
            })()
            .map_err(|said| StepError(said.into()))
        }
        fn check_lanes(&self, folder: &Path, purpose: Purpose) -> Result<usize, StepError> {
            (|| -> Result<usize, String> {
                let folder = folder.display().to_string();
                self.checked
                    .borrow_mut()
                    .push(format!("lanes {folder} for {purpose:?}"));
                if self.bad_lanes.iter().any(|bad| *bad == folder) {
                    return Err(format!(
                        "{folder}/reviewer.md: the header has no name: line"
                    ));
                }
                Ok(2)
            })()
            .map_err(|said| StepError(said.into()))
        }
        fn import_lanes(&self, record: &Record, folder: &Path) -> Result<String, StepError> {
            (|| -> Result<String, String> {
                self.did(format!(
                    "import lanes {} into {}",
                    folder.display(),
                    record.mode.name()
                ));
                if self.fails_once("lanes") {
                    return Err("lane reviewer: the lane needs instructions".into());
                }
                Ok("created reviewer (version 1)".into())
            })()
            .map_err(|said| StepError(said.into()))
        }
        /// Refuses a malformed key with kkt-keys' own check, as the
        /// program's steps do.
        fn check_typed_key(&self, key: &str) -> Result<(), StepError> {
            {
                let done: Result<(), String> =
                    { kkt_keys::check_access_key(key).map_err(|e| e.to_string()) };
                done
            }
            .map_err(|said| StepError(said.into()))
        }
    }

    impl SwitchSteps for Fake {
        fn connected_clients(&self) -> Result<Vec<Client>, StepError> {
            Ok(self.connected.clone())
        }
        fn client_url(&self, client: Client) -> Result<Option<String>, StepError> {
            Ok(self
                .client_urls
                .iter()
                .find(|(c, _)| *c == client)
                .map(|(_, url)| (*url).to_string()))
        }
        fn recorded(&self) -> Result<Option<Record>, StepError> {
            self.earlier
                .clone()
                .transpose()
                .map_err(|said| StepError(said.into()))
        }
        fn write_record(&self, record: &Record) -> Result<(), StepError> {
            let clients = match &record.clients {
                Some(server) => format!(" clients={}", server.url),
                None => String::new(),
            };
            self.did(format!(
                "record {} {}{clients}",
                record.mode.name(),
                record.url
            ));
            Ok(())
        }
        fn connect(&self, client: Client, record: &Record) -> Result<String, StepError> {
            let server = record.for_clients();
            let key = server.key_file.as_deref().map(|k| k.display().to_string());
            self.did(format!(
                "connect {} key={}",
                client.name(),
                key.unwrap_or_default()
            ));
            match self.fail_connect {
                Some(failing) if failing == client => Err(StepError("bad config file".into())),
                _ if self.fails_once(client.name()) => Err(StepError("bad config file".into())),
                _ => Ok(format!("connected {}", client.name())),
            }
        }
        /// Refuses an address that is not http:// or https://, or that holds
        /// credentials, a query or a fragment, in the words of
        /// kkt-deployment's rule, which the program's steps apply, before
        /// any server is asked. Like the rule's, the words never repeat the
        /// address.
        fn validate_address(&self, url: &str) -> Result<(), StepError> {
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err(StepError(
                    "URL must be an absolute http:// or https:// address".into(),
                ));
            }
            if url.contains('@') || url.contains('?') || url.contains('#') {
                return Err(StepError(
                    "put credentials in the key file, not in the URL; query strings and fragments are not supported"
                        .into(),
                ));
            }
            Ok(())
        }

        fn check_address(&self, url: &str) -> Result<(), StepError> {
            self.validate_address(url)?;
            let checked = format!("address {url}");
            let gone = self.flaky == Some(url) && self.checked().contains(&checked);
            self.checked.borrow_mut().push(checked);
            if gone || self.bad_addresses.contains(&url) {
                return Err(StepError("problem: server: connection refused".into()));
            }
            if let Some((_, problem)) = self.address_problems.iter().find(|(at, _)| *at == url) {
                return Err(StepError((*problem).into()));
            }
            Ok(())
        }
        fn check_key(&self, url: &str, key: &ClientKey) -> Result<(), StepError> {
            let key = shown(key);
            self.checked
                .borrow_mut()
                .push(format!("key {key} for {url}"));
            if self.flaky == Some(url) {
                return Err(StepError("problem: MCP: connection reset".into()));
            }
            if self.bad_keys.contains(&key) {
                return Err(StepError(
                    "problem: key accepted: server returned 401".into(),
                ));
            }
            Ok(())
        }
        /// Checks the address as [`SwitchSteps::check_address`] does; one
        /// in `no_https` is refused as having no https there.
        fn check_https_address(&self, url: &str) -> Result<(), HttpsRefused> {
            if self.no_https.contains(&url) {
                self.validate_address(url).map_err(HttpsRefused::Failed)?;
                self.checked.borrow_mut().push(format!("address {url}"));
                return Err(HttpsRefused::Absent(StepError(
                    "problem: server: nothing listens there".into(),
                )));
            }
            if self.unanswered.contains(&url) {
                self.validate_address(url).map_err(HttpsRefused::Failed)?;
                self.checked.borrow_mut().push(format!("address {url}"));
                return Err(HttpsRefused::Unanswered(StepError(
                    "problem: server: operation timed out".into(),
                )));
            }
            self.check_address(url).map_err(HttpsRefused::Failed)
        }
    }

    impl AdoptSteps for Fake {
        fn unrecorded(&self) -> Result<Option<Unrecorded>, StepError> {
            // As the real steps: a note covers the server.
            if self.unfinished.borrow().is_some() {
                return Ok(None);
            }
            self.unrecorded
                .clone()
                .transpose()
                .map_err(|said| StepError(said.into()))
        }
    }

    /// How a fake install shows the extra host names: nothing when none.
    fn hosts(allow_hosts: &[String]) -> String {
        match allow_hosts {
            [] => String::new(),
            hosts => format!(" hosts={}", hosts.join(",")),
        }
    }

    /// A key long enough to be valid.
    const KEY: &str = "0123456789abcdefghijklmnopqrstuvwxyz";

    fn client_flags() -> Answers {
        Answers {
            purpose: Some(Purpose::Client),
            url: Some("https://kkt.tail1234.ts.net/mcp".into()),
            key_file: Some("/keys/kkt".into()),
            clients: Some(vec![Client::Codex]),
            allow_kkt: Some(false),
            ..Answers::default()
        }
    }

    #[test]
    fn with_every_flag_given_nothing_is_asked() {
        let (ask, steps) = (Script::default(), Fake::default());
        let record = run(&client_flags(), "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(
            record,
            Record {
                mode: Mode::Client,
                written_by: "0.4.0".into(),
                url: "https://kkt.tail1234.ts.net/mcp".into(),
                key_file: Some("/keys/kkt".into()),
                clients: None,
            }
        );
        assert!(ask.asked.borrow().is_empty());
        assert_eq!(
            steps.done(),
            [
                "doctor",
                "connect codex key=/keys/kkt",
                "record client https://kkt.tail1234.ts.net/mcp"
            ]
        );
    }

    #[test]
    fn docker_is_offered_first_and_recommended() {
        assert_eq!(
            Purpose::ALL,
            [Purpose::Docker, Purpose::Service, Purpose::Client]
        );
        assert!(Purpose::Docker.describe().ends_with("(Recommended)"));
        assert!(!Purpose::Service.describe().contains("Recommended"));
        assert!(!Purpose::Client.describe().contains("Recommended"));
    }

    #[test]
    fn walk_every_setup_question_accepting_defaults() {
        let ask = Script::with(vec![
            Reply::Enter,
            Reply::Enter,
            Reply::Enter,
            Reply::Enter,
            Reply::Enter,
            Reply::Enter,
        ]);
        let steps = Fake {
            clients: vec![Client::Codex],
            ..Fake::default()
        };
        let record = run(&Answers::default(), "0.6.0", "/mcp", &ask, &steps).expect("server setup");
        assert!(matches!(record.mode, Mode::Docker(_)));
        // Enter leaves the clients asking before they use kkt.
        assert!(!steps.done().iter().any(|d| d.starts_with("allow kkt")));
        assert!(
            steps
                .done()
                .contains(&"install docker tailscale=false hosts=host.docker.internal".into())
        );
        assert_eq!(
            *ask.defaults.borrow(),
            [
                None,
                Some(false),
                Some(true),
                Some(false),
                Some(true),
                Some(false)
            ]
        );
        // Setup asks nothing about lanes, and imports none without --lanes.
        assert!(!ask.asked.borrow().iter().any(|a| a == "--lanes"));
        assert!(!steps.done().iter().any(|d| d.starts_with("import lanes")));
        assert!(steps.checked().is_empty());

        // With no record, Enter takes this machine's host and port; a local
        // server answers over http, not https.
        let ask = Script::with(vec![Reply::Choose(2), Reply::Enter, Reply::Enter]);
        let steps = Fake {
            bad_addresses: vec!["https://127.0.0.1:7420/mcp"],
            no_https: vec!["https://127.0.0.1:7420/mcp"],
            ..Fake::default()
        };
        let record = run(&Answers::default(), "0.6.0", "/mcp", &ask, &steps).expect("client setup");
        assert_eq!(flow::DEFAULT_SETUP_URL, "127.0.0.1:7420");
        assert_eq!(record.url, "http://127.0.0.1:7420/mcp");
        assert_eq!(record.key_file, None);
        assert_eq!(
            steps.checked(),
            [
                "address https://127.0.0.1:7420/mcp",
                "address http://127.0.0.1:7420/mcp",
                "key none for http://127.0.0.1:7420/mcp",
            ]
        );
        assert!(
            ask.told
                .borrow()
                .contains(&"Using http://127.0.0.1:7420/mcp".to_string()),
            "{:?}",
            ask.told.borrow()
        );

        let ask = Script::with(vec![Reply::Enter, Reply::Enter]);
        let steps = with_left_over(Fake {
            fail_once: RefCell::new(vec!["doctor"]),
            ..Fake::default()
        });
        run(&Answers::default(), "0.6.0", "/mcp", &ask, &steps).expect("continue and retry");
        assert_eq!(*ask.asked.borrow(), ["Continue that setup?", "Try again?"]);
        assert_eq!(*ask.defaults.borrow(), [Some(true), Some(true)]);
    }

    #[test]
    fn every_question_comes_before_anything_changes() {
        let ask = Script::with(vec![
            Reply::Choose(1),
            Reply::Confirm(true),
            Reply::Confirm(true),
            Reply::Confirm(true),
            Reply::Text("sentinel"),
            Reply::Confirm(true),
            Reply::Confirm(false),
            Reply::Confirm(true),
        ]);
        let steps = Fake {
            clients: vec![Client::ClaudeCode, Client::OpenCode],
            ..Fake::default()
        };
        let answers = Answers {
            lanes: Some(Some("/home/sam/lanes".into())),
            ..Answers::default()
        };
        let record = run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(record.mode, Mode::Service { tailscale: true });
        assert_eq!(
            *ask.defaults.borrow(),
            [
                None,
                Some(false),
                Some(true),
                Some(false),
                None,
                Some(true),
                Some(true),
                Some(false)
            ]
        );
        assert_eq!(
            *ask.asked.borrow(),
            [
                "--mode",
                "--tailscale or --no-tailscale",
                "--allow-host host.docker.internal, or --allow-host none",
                "--admin-key or --no-admin-key",
                "--admin-name",
                "--clients",
                "--clients",
                "--allow-kkt or --no-allow-kkt"
            ]
        );
        assert_eq!(*steps.admin_names.borrow(), ["admin-sentinel"]);
        // The lanes folder is checked with the answers, before the install.
        assert_eq!(steps.checked(), ["lanes /home/sam/lanes for Service"]);
        assert_eq!(
            steps.done(),
            [
                "note unfinished service begun clients=claude-code",
                "install service tailscale=true hosts=host.docker.internal",
                "note unfinished service installed http://127.0.0.1:7420/mcp clients=claude-code",
                "admin key for service",
                "doctor",
                "connect claude-code key=/home/sam/.config/kkt/access-key",
                "allow kkt in claude-code",
                "record service http://127.0.0.1:7420/mcp",
                "forget unfinished",
                "import lanes /home/sam/lanes into service"
            ]
        );
        let told = ask.told.borrow();
        assert!(told.iter().any(|t| t == "ok: all checks"), "{told:?}");
        assert!(
            told.iter().any(|t| t
                == "This machine is set up as service; clients use http://127.0.0.1:7420/mcp, \
                    and the web page is at http://127.0.0.1:7420/."),
            "{told:?}"
        );
        assert_eq!(
            told.last().map(String::as_str),
            Some("created reviewer (version 1)")
        );
    }

    #[test]
    fn yes_connects_every_client_found_without_asking() {
        let ask = Script::default();
        let steps = Fake {
            clients: vec![Client::ClaudeCode, Client::Codex],
            ..Fake::default()
        };
        let answers = Answers {
            purpose: Some(Purpose::Docker),
            tailscale: Some(false),
            allow_hosts: Some(vec!["host.docker.internal".into()]),
            yes: true,
            ..Answers::default()
        };
        let record = run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert!(matches!(record.mode, Mode::Docker(ref d) if !d.tailscale));
        assert!(ask.asked.borrow().is_empty());
        assert!(
            steps
                .done()
                .contains(&"install docker tailscale=false hosts=host.docker.internal".to_string())
        );
        let connected: Vec<String> = steps
            .done()
            .into_iter()
            .filter(|d| d.starts_with("connect"))
            .collect();
        assert_eq!(connected.len(), 2, "{connected:?}");
    }

    fn allowed(steps: &Fake) -> Vec<String> {
        steps
            .done()
            .into_iter()
            .filter(|d| d.starts_with("allow kkt"))
            .collect()
    }

    #[test]
    fn without_a_terminal_or_flag_clients_are_not_allowed_kkt() {
        let ask = Script::default();
        let steps = Fake::default();
        let answers = Answers {
            allow_kkt: None,
            ..client_flags()
        };
        run(&answers, "0.11.0", "/mcp", &ask, &steps).expect("setup");
        assert!(ask.asked.borrow().is_empty());
        assert!(allowed(&steps).is_empty());
    }

    #[test]
    fn allowing_kkt_follows_connecting_and_passes_over_a_client_with_no_setting() {
        let ask = Script::default();
        let steps = Fake::default();
        let answers = Answers {
            clients: Some(vec![Client::MuseCode, Client::ClaudeCode, Client::Codex]),
            allow_kkt: Some(true),
            ..client_flags()
        };
        run(&answers, "0.11.0", "/mcp", &ask, &steps).expect("setup");
        assert!(ask.asked.borrow().is_empty());
        assert_eq!(
            steps.done(),
            [
                "doctor",
                "connect muse-code key=/keys/kkt",
                "connect claude-code key=/keys/kkt",
                "connect codex key=/keys/kkt",
                "allow kkt in claude-code",
                "allow kkt in codex",
                "record client https://kkt.tail1234.ts.net/mcp"
            ]
        );
        let told = ask.told.borrow();
        assert!(
            told.iter()
                .any(|t| t.starts_with("Muse Code has no setting")),
            "{told:?}"
        );
        assert!(told.iter().any(|t| t == "allowed kkt in codex"), "{told:?}");
    }

    #[test]
    fn saying_no_to_allowing_kkt_changes_nothing() {
        let ask = Script::with(vec![Reply::Confirm(false)]);
        let steps = Fake::default();
        let answers = Answers {
            allow_kkt: None,
            ..client_flags()
        };
        run(&answers, "0.11.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(*ask.asked.borrow(), ["--allow-kkt or --no-allow-kkt"]);
        assert!(allowed(&steps).is_empty());
    }

    #[test]
    fn allowing_kkt_is_not_asked_without_a_client_that_can() {
        for clients in [Vec::new(), vec![Client::MuseCode]] {
            let ask = Script::with(Vec::new());
            let steps = Fake::default();
            let answers = Answers {
                clients: Some(clients),
                allow_kkt: None,
                ..client_flags()
            };
            run(&answers, "0.11.0", "/mcp", &ask, &steps).expect("setup");
            assert!(ask.asked.borrow().is_empty(), "{:?}", ask.asked.borrow());
            assert!(allowed(&steps).is_empty());
        }
    }

    #[test]
    fn a_client_that_cannot_be_allowed_kkt_is_reported_and_setup_finishes() {
        let ask = Script::default();
        let steps = Fake {
            fail_allow: Some(Client::ClaudeCode),
            ..Fake::default()
        };
        let answers = Answers {
            clients: Some(vec![Client::ClaudeCode, Client::Codex]),
            allow_kkt: Some(true),
            ..client_flags()
        };
        run(&answers, "0.11.0", "/mcp", &ask, &steps).expect("setup finishes");
        assert_eq!(
            allowed(&steps),
            ["allow kkt in claude-code", "allow kkt in codex"]
        );
        assert!(steps.recorded());
        let told = ask.told.borrow();
        assert!(
            told.iter().any(|t| t
                == "Could not allow kkt in Claude Code: bad settings file. Setup goes on \
                    without it; `kkt setup --allow-kkt` tries again."),
            "{told:?}"
        );
    }

    #[test]
    fn at_a_terminal_a_failed_permission_change_is_offered_again() {
        let ask = Script::with(vec![Reply::Confirm(false)]);
        let steps = Fake {
            fail_allow: Some(Client::Codex),
            ..Fake::default()
        };
        let answers = Answers {
            allow_kkt: Some(true),
            ..client_flags()
        };
        run(&answers, "0.11.0", "/mcp", &ask, &steps).expect("setup finishes");
        assert_eq!(*ask.asked.borrow(), ["Try again?"]);
        assert!(steps.recorded());
        let told = ask.told.borrow();
        assert!(
            told.iter()
                .any(|t| t.starts_with("Could not allow kkt in Codex. Setup goes on")),
            "{told:?}"
        );
    }

    #[test]
    fn a_continued_setup_allows_kkt_only_with_the_flag() {
        for (flag, expected) in [(None, 0), (Some(true), 1)] {
            let ask = Script::default();
            let mut noted = left_over();
            noted.clients = vec![Client::Codex];
            let steps = Fake::default();
            *steps.unfinished.borrow_mut() = Some(noted);
            let answers = Answers {
                allow_kkt: flag,
                ..Answers::default()
            };
            run(&answers, "0.11.0", "/mcp", &ask, &steps).expect("continued");
            assert!(ask.asked.borrow().is_empty());
            assert_eq!(allowed(&steps).len(), expected, "{flag:?}");
            // Without the flag, setup says permissions were left alone and
            // how to change them.
            let told = ask.told.borrow();
            let said = told.iter().any(|t| {
                t.starts_with("Continuing does not ask") && t.contains("`kkt setup --allow-kkt`")
            });
            assert_eq!(said, flag.is_none(), "{told:?}");
        }
    }

    #[test]
    fn without_a_terminal_or_flag_no_admin_key_is_made() {
        let ask = Script::default();
        let steps = Fake::default();
        let answers = Answers {
            purpose: Some(Purpose::Docker),
            tailscale: Some(false),
            allow_hosts: Some(Vec::new()),
            clients: Some(Vec::new()),
            ..Answers::default()
        };
        run(&answers, "0.6.0", "/mcp", &ask, &steps).expect("setup");
        assert!(ask.asked.borrow().is_empty());
        assert!(!steps.done().iter().any(|d| d.starts_with("admin key")));
    }

    #[test]
    fn the_admin_key_flag_adds_one_after_the_install_and_before_the_check() {
        let steps = Fake::default();
        let answers = Answers {
            admin_key: Some(true),
            ..docker_flags()
        };
        run(&answers, "0.6.0", "/mcp", &Script::default(), &steps).expect("setup");
        // Without a terminal or --admin-name, the default name.
        assert_eq!(*steps.admin_names.borrow(), ["admin-supervisor"]);
        let done = steps.done();
        let installed = done.iter().position(|d| d.contains("installed")).unwrap();
        let admin = done.iter().position(|d| d == "admin key for docker");
        let doctor = done.iter().position(|d| d == "doctor").unwrap();
        assert_eq!(admin, Some(installed + 1), "{done:?}");
        assert!(installed + 1 < doctor, "{done:?}");
    }

    #[test]
    fn the_admin_key_flag_on_a_continued_setup_adds_one_without_installing() {
        let steps = with_left_over(Fake::default());
        let answers = Answers {
            admin_key: Some(true),
            admin_name: Some("night-owl".into()),
            ..docker_flags()
        };
        run(&answers, "0.6.0", "/mcp", &Script::default(), &steps).expect("setup");
        assert_eq!(steps.done()[..2], ["admin key for docker", "doctor"]);
        assert_eq!(*steps.admin_names.borrow(), ["admin-night-owl"]);
    }

    #[test]
    fn a_bad_admin_name_stops_setup_before_it_changes_anything() {
        let steps = Fake::default();
        let answers = Answers {
            admin_key: Some(true),
            admin_name: Some("Night Owl".into()),
            ..docker_flags()
        };
        let error = run(&answers, "0.6.0", "/mcp", &Script::default(), &steps)
            .expect_err("refused")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "the admin name must be lowercase letters and digits, in words joined by single hyphens, such as `sentinel` (which becomes `admin-sentinel`); got \"Night Owl\""
        );
        assert!(error.contains("admin name"), "{error}");
        assert!(steps.done().is_empty(), "{:?}", steps.done());
    }

    #[test]
    fn a_failed_admin_key_step_records_nothing_and_says_how_to_finish() {
        let steps = Fake {
            fail_once: RefCell::new(vec!["admin key"]),
            ..Fake::default()
        };
        let answers = Answers {
            admin_key: Some(true),
            ..docker_flags()
        };
        let error = run(&answers, "0.6.0", "/mcp", &Script::default(), &steps)
            .expect_err("fails")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "kkt did not answer\nAn earlier `kkt setup` installed a server here in Docker, from /home/sam/.local/share/kashkeshet/docker, for clients at https://kkt.tail1234.ts.net/mcp, but stopped before recording it. Until then, `kkt upgrade` and `kkt uninstall` do not manage it. Run `kkt setup` again to finish: it continues from the connection check."
        );
        assert!(error.contains("kkt did not answer"), "{error}");
        assert!(error.contains("Run `kkt setup` again to finish"), "{error}");
        assert!(!steps.recorded());
        assert!(steps.unfinished.borrow().is_some());

        // Continuing the setup with the flag runs the admin key step again,
        // without installing again, and records it once that works.
        run(&answers, "0.6.0", "/mcp", &Script::default(), &steps).expect("continued");
        let done = steps.done();
        assert_eq!(
            done.iter().filter(|d| *d == "admin key for docker").count(),
            2,
            "{done:?}"
        );
        assert_eq!(
            done.iter().filter(|d| d.starts_with("install")).count(),
            1,
            "{done:?}"
        );
        assert!(steps.recorded());
    }

    #[test]
    fn saying_no_containers_adds_no_host_names() {
        let ask = Script::with(vec![Reply::Confirm(false)]);
        let steps = Fake::default();
        let answers = Answers {
            purpose: Some(Purpose::Docker),
            tailscale: Some(false),
            clients: Some(Vec::new()),
            admin_key: Some(false),
            lanes: Some(None),
            ..Answers::default()
        };
        run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(
            *ask.asked.borrow(),
            ["--allow-host host.docker.internal, or --allow-host none"]
        );
        assert!(
            steps
                .done()
                .contains(&"install docker tailscale=false".to_string())
        );
    }

    #[test]
    fn no_clients_means_none_are_looked_for() {
        let steps = Fake {
            clients: vec![Client::ClaudeCode],
            ..Fake::default()
        };
        let answers = Answers {
            clients: Some(Vec::new()),
            ..client_flags()
        };
        run(&answers, "0.4.0", "/mcp", &Script::default(), &steps).expect("setup");
        assert_eq!(steps.done()[..1], ["doctor"]);
        assert!(!steps.done().iter().any(|d| d.starts_with("connect")));
    }

    #[test]
    fn a_missing_answer_changes_nothing() {
        // No scripted replies: the first question asked fails, as with no
        // terminal. Here that is whether to connect a client that was found.
        let steps = Fake {
            clients: vec![Client::Codex],
            ..Fake::default()
        };
        let answers = Answers {
            clients: None,
            ..client_flags()
        };
        let ask = Refusing;
        let error = run(&answers, "0.4.0", "/mcp", &ask, &steps)
            .expect_err("unanswered")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "no terminal to ask whether to connect Codex to kkt; pass --clients"
        );
        assert!(error.contains("pass --clients"), "{error}");
        assert!(steps.done().is_empty(), "{:?}", steps.done());
    }

    /// Asks no one: every question fails as it does with no terminal.
    struct Refusing;

    impl Ask for Refusing {
        fn interactive(&self) -> bool {
            false
        }
        fn choose(&self, question: Question, _: &[&str], _: usize) -> Result<usize, AskError> {
            Err(unanswered(question))
        }
        fn confirm(&self, question: Question) -> Result<bool, AskError> {
            Err(unanswered(question))
        }
        fn text(&self, question: Question, _: &str) -> Result<String, AskError> {
            Err(unanswered(question))
        }
        fn tell(&self, _: &str) {}
    }

    /// A server install that cannot be noted first is not started, and says
    /// so, pinned exactly.
    #[test]
    fn an_install_that_cannot_be_noted_first_is_not_started() {
        let steps = Fake {
            fail_once: RefCell::new(vec!["note"]),
            ..Fake::default()
        };
        let answers = Answers {
            purpose: Some(Purpose::Service),
            tailscale: Some(false),
            allow_hosts: Some(Vec::new()),
            clients: Some(Vec::new()),
            ..Answers::default()
        };
        let error = run(&answers, "0.4.0", "/mcp", &Script::default(), &steps)
            .expect_err("not noted")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error,
            "could not write the note\nsetup notes the install before starting it, so nothing was changed"
        );
        assert!(
            !steps.done().iter().any(|d| d.starts_with("install")),
            "{:?}",
            steps.done()
        );
    }

    /// At a terminal, a failed step offers to try again; when that question
    /// gets no answer, both are said, pinned exactly.
    #[test]
    fn a_failed_step_whose_retry_question_gets_no_answer_says_both() {
        /// At a terminal, but with no answer to give.
        struct NoAnswer;
        impl Ask for NoAnswer {
            fn interactive(&self) -> bool {
                true
            }
            fn choose(&self, question: Question, _: &[&str], _: usize) -> Result<usize, AskError> {
                Err(unanswered(question))
            }
            fn confirm(&self, question: Question) -> Result<bool, AskError> {
                Err(unanswered(question))
            }
            fn text(&self, question: Question, _: &str) -> Result<String, AskError> {
                Err(unanswered(question))
            }
            fn tell(&self, _: &str) {}
        }
        let steps = Fake {
            fail_install: true,
            ..Fake::default()
        };
        let answers = Answers {
            purpose: Some(Purpose::Service),
            tailscale: Some(false),
            allow_hosts: Some(Vec::new()),
            clients: Some(Vec::new()),
            allow_kkt: Some(false),
            admin_key: Some(false),
            ..Answers::default()
        };
        let error = run(&answers, "0.4.0", "/mcp", &NoAnswer, &steps)
            .expect_err("unanswered")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error,
            "launchctl failed\nno terminal to ask whether to try again\nAn earlier `kkt setup` began to install a server here as a service, but stopped before the install finished; parts of it may be running. Until then, `kkt upgrade` and `kkt uninstall` do not manage it. Run `kkt setup` again to finish: it continues from the install."
        );
    }

    #[test]
    fn a_failed_install_writes_no_record() {
        let steps = Fake {
            fail_install: true,
            ..Fake::default()
        };
        let answers = Answers {
            purpose: Some(Purpose::Service),
            tailscale: Some(false),
            allow_hosts: Some(Vec::new()),
            clients: Some(Vec::new()),
            ..Answers::default()
        };
        let error = run(&answers, "0.4.0", "/mcp", &Script::default(), &steps)
            .expect_err("fails")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "launchctl failed\nAn earlier `kkt setup` began to install a server here as a service, but stopped before the install finished; parts of it may be running. Until then, `kkt upgrade` and `kkt uninstall` do not manage it. Run `kkt setup` again to finish: it continues from the install."
        );
        assert!(error.starts_with("launchctl failed\n"), "{error}");
        assert!(error.contains("continues from the install"), "{error}");
        assert_eq!(
            steps.done(),
            [
                "note unfinished service begun",
                "install service tailscale=false"
            ]
        );
        assert!(!steps.recorded());
    }

    #[test]
    fn a_typed_key_is_kept_only_once_the_server_accepts_it() {
        let ask = Script::with(vec![
            Reply::Text(" https://kkt.example/mcp "),
            Reply::Text(KEY),
        ]);
        let steps = Fake::default();
        let answers = Answers {
            purpose: Some(Purpose::Client),
            clients: Some(vec![Client::Codex]),
            allow_kkt: Some(false),
            ..Answers::default()
        };
        let record = run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(record.url, "https://kkt.example/mcp");
        assert_eq!(
            record.key_file,
            Some("/home/sam/.config/kkt/client-access-key-abc".into())
        );
        assert_eq!(*ask.asked.borrow(), ["--url", "--key-file"]);
        assert_eq!(
            steps.done(),
            [
                format!("stage key {KEY}"),
                "doctor".into(),
                "keep key for https://kkt.example/mcp".into(),
                "connect codex key=/home/sam/.config/kkt/client-access-key-abc".into(),
                "record client https://kkt.example/mcp".into(),
            ]
        );
    }

    #[test]
    fn a_rejected_key_is_discarded_and_nothing_recorded() {
        // At a terminal, the person declines to try the check again.
        let ask = Script::with(vec![Reply::Text(KEY), Reply::Confirm(false)]);
        let steps = Fake {
            fail_doctor: true,
            ..Fake::default()
        };
        let answers = Answers {
            key_file: None,
            ..client_flags()
        };
        let error = run(&answers, "0.4.0", "/mcp", &ask, &steps)
            .expect_err("rejected")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "the connection check found problems (see the fixes above), so nothing was recorded; fix that and run `kkt setup` again"
        );
        assert!(error.contains("nothing was recorded"), "{error}");
        assert!(error.ends_with("run `kkt setup` again"), "{error}");
        assert_eq!(*ask.asked.borrow(), ["--key-file", "Try again?"]);
        assert_eq!(
            steps.done(),
            [
                format!("stage key {KEY}"),
                "doctor".into(),
                "discard key".into()
            ]
        );
        assert!(
            ask.told
                .borrow()
                .iter()
                .any(|t| t.ends_with("did not work:\nproblem: key rejected"))
        );
    }

    #[test]
    fn a_malformed_key_is_refused_word_for_word_before_any_check() {
        for (typed, refusal) in [
            (
                "short",
                "that key is not valid: access_key_file must hold a key of at least 32 \
                 characters",
            ),
            (
                "0123456789abcdef 0123456789abcdef",
                "that key is not valid: access_key_file must hold only printable ASCII with no \
                 spaces",
            ),
        ] {
            let ask = Script::with(vec![Reply::Text(typed), Reply::Text(KEY)]);
            let steps = Fake::default();
            let answers = Answers {
                key_file: None,
                ..client_flags()
            };
            run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
            assert_eq!(ask.told.borrow()[0], refusal, "{typed}");
            assert_eq!(*ask.asked.borrow(), ["--key-file", "--key-file"], "{typed}");
            assert_eq!(
                steps.checked(),
                [
                    "address https://kkt.tail1234.ts.net/mcp".to_string(),
                    format!("key typed {KEY} for https://kkt.tail1234.ts.net/mcp"),
                ],
                "{typed}"
            );
        }
    }

    #[test]
    fn a_malformed_key_is_asked_for_again_without_a_check() {
        let ask = Script::with(vec![Reply::Text("short"), Reply::Text(KEY)]);
        let steps = Fake::default();
        let answers = Answers {
            key_file: None,
            ..client_flags()
        };
        run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(*ask.asked.borrow(), ["--key-file", "--key-file"]);
        assert!(
            ask.told.borrow()[0].starts_with("that key is not valid"),
            "{:?}",
            ask.told.borrow()
        );
        assert_eq!(
            steps.checked(),
            [
                "address https://kkt.tail1234.ts.net/mcp".to_string(),
                format!("key typed {KEY} for https://kkt.tail1234.ts.net/mcp"),
            ]
        );
    }

    #[test]
    fn a_wrong_address_is_asked_for_again_before_the_key() {
        let ask = Script::with(vec![
            Reply::Text("https://kkt.typo.ts.net/mcp"),
            Reply::Text("https://kkt.tail1234.ts.net/mcp"),
        ]);
        let steps = Fake {
            bad_addresses: vec!["https://kkt.typo.ts.net/mcp"],
            ..Fake::default()
        };
        let answers = Answers {
            url: None,
            ..client_flags()
        };
        let record = run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(record.url, "https://kkt.tail1234.ts.net/mcp");
        assert_eq!(*ask.asked.borrow(), ["--url", "--url"]);
        assert_eq!(
            ask.told.borrow()[0],
            "That address did not work:\nproblem: server: connection refused"
        );
        assert_eq!(
            steps.checked(),
            [
                "address https://kkt.typo.ts.net/mcp",
                "address https://kkt.tail1234.ts.net/mcp",
                "key file /keys/kkt for https://kkt.tail1234.ts.net/mcp",
            ]
        );
    }

    #[test]
    fn an_address_with_another_scheme_is_asked_for_again() {
        let ask = Script::with(vec![
            Reply::Text("ftp://kkt.tail1234.ts.net"),
            Reply::Text("https://kkt.tail1234.ts.net/mcp"),
        ]);
        let steps = Fake::default();
        let answers = Answers {
            url: None,
            ..client_flags()
        };
        run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert!(
            ask.told.borrow()[0].contains("http:// or https://"),
            "{:?}",
            ask.told.borrow()
        );
        assert_eq!(
            steps.checked()[0],
            "address https://kkt.tail1234.ts.net/mcp"
        );
    }

    /// A host alone is tried over https, with the MCP path; the address that
    /// answers is recorded and said (#700).
    #[test]
    fn a_host_and_port_is_completed_with_https_and_the_mcp_path() {
        let ask = Script::with(vec![Reply::Text("kkt.tail1234.ts.net")]);
        let steps = Fake::default();
        let answers = Answers {
            url: None,
            ..client_flags()
        };
        let record = run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(record.url, "https://kkt.tail1234.ts.net/mcp");
        assert_eq!(*ask.asked.borrow(), ["--url"]);
        assert_eq!(
            ask.told.borrow()[0],
            "Using https://kkt.tail1234.ts.net/mcp"
        );
        assert_eq!(
            steps.checked(),
            [
                "address https://kkt.tail1234.ts.net/mcp",
                "key file /keys/kkt for https://kkt.tail1234.ts.net/mcp",
            ]
        );

        // A path given is kept, and a port.
        let steps = Fake::default();
        let answers = Answers {
            url: Some("kkt.example:8443/behind/mcp".into()),
            ..client_flags()
        };
        let record = run(&answers, "0.4.0", "/mcp", &Script::default(), &steps).expect("setup");
        assert_eq!(record.url, "https://kkt.example:8443/behind/mcp");
    }

    /// A host on this machine with no https there (nothing listens, or the
    /// server does not speak TLS) is tried over http, with the path setup's
    /// caller serves at.
    #[test]
    fn a_host_on_this_machine_with_no_https_falls_back_to_http() {
        for host in [
            "127.0.0.1:7420",
            "127.1.2.3:7420",
            "localhost:7420",
            "[::1]:7420",
        ] {
            let https: &'static str = format!("https://{host}/kkt").leak();
            let http = format!("http://{host}/kkt");
            let steps = Fake {
                bad_addresses: vec![https],
                no_https: vec![https],
                ..Fake::default()
            };
            let answers = Answers {
                url: Some(format!(" {host} ")),
                ..client_flags()
            };
            let record = run(&answers, "0.4.0", "/kkt", &Script::default(), &steps).expect("setup");
            assert_eq!(record.url, http, "{host}");
            assert_eq!(
                steps.checked(),
                [
                    format!("address {https}"),
                    format!("address {http}"),
                    format!("key file /keys/kkt for {http}"),
                ],
                "{host}"
            );
        }
    }

    /// Any other https failure on this machine stops setup with its
    /// problem, and http is never tried and no key is checked: a certificate
    /// that is not trusted, and an https server that answers but fails the
    /// MCP check (#700).
    #[test]
    fn another_https_failure_on_this_machine_stops_setup() {
        let https = "https://127.0.0.1:7420/mcp";
        for problem in [
            "problem: server: error sending request for url (https://127.0.0.1:7420/mcp): \
             invalid peer certificate: UnknownIssuer",
            "problem: MCP: server returned 404 Not Found",
        ] {
            // There is https there: whatever answers speaks TLS.
            let steps = Fake {
                address_problems: vec![(https, problem)],
                ..Fake::default()
            };
            let answers = Answers {
                url: Some("127.0.0.1:7420".into()),
                ..client_flags()
            };
            let error = run(&answers, "0.4.0", "/mcp", &Script::default(), &steps)
                .expect_err("https fails")
                .to_string();
            assert!(error.ends_with(&format!("\n{problem}")), "{error}");
            assert!(!error.contains("http://"), "{error}");
            assert_eq!(
                steps.checked(),
                [format!("address {https}")],
                "no http probe and no key check: {problem}"
            );
            assert!(steps.done().is_empty());
        }
    }

    /// A host on another machine is never tried over plain http, where the
    /// key checked next would cross the network in clear. With no https
    /// there, setup says how to give the http address instead; any other
    /// https failure is the answer, as on this machine.
    #[test]
    fn a_host_on_another_machine_is_tried_only_over_https() {
        for host in ["192.168.1.5:7420", "kkt.typo.ts.net", "127.0.0.1.example"] {
            let https: &'static str = format!("https://{host}/mcp").leak();
            let steps = Fake {
                bad_addresses: vec![https],
                no_https: vec![https],
                ..Fake::default()
            };
            let answers = Answers {
                url: Some(host.into()),
                ..client_flags()
            };
            let error = run(&answers, "0.4.0", "/mcp", &Script::default(), &steps)
                .expect_err("no https")
                .to_string();
            assert!(
                error.ends_with(&format!(
                    "{https}: problem: server: nothing listens there\n\
                     For a server on another machine, setup tries only https. If the server \
                     uses plain http, give its full address, such as http://{host}/mcp"
                )),
                "{error}"
            );
            assert!(error.contains("--url"), "{error}");
            assert_eq!(steps.checked(), [format!("address {https}")], "{host}");
            assert!(steps.done().is_empty());

            // An https server there that fails the check: its problem alone.
            let steps = Fake {
                bad_addresses: vec![https],
                ..Fake::default()
            };
            let error = run(&answers, "0.4.0", "/mcp", &Script::default(), &steps)
                .expect_err("https fails")
                .to_string();
            assert!(
                error.ends_with("\nproblem: server: connection refused"),
                "{error}"
            );
            assert!(!error.contains("http://"), "{error}");
        }
    }

    /// A host on another machine where nothing answers over https at all,
    /// as when the request times out, gets the hint to give the http
    /// address too; on this machine it stops with its problem and is not
    /// tried over http (N1).
    #[test]
    fn a_host_where_nothing_answers_over_https_gets_the_hint_only_off_this_machine() {
        let https = "https://10.29.31.2:17599/mcp";
        let steps = Fake {
            unanswered: vec![https],
            ..Fake::default()
        };
        let answers = Answers {
            url: Some("10.29.31.2:17599".into()),
            ..client_flags()
        };
        let error = run(&answers, "0.4.0", "/mcp", &Script::default(), &steps)
            .expect_err("nothing answers")
            .to_string();
        assert!(
            error.ends_with(
                "https://10.29.31.2:17599/mcp: problem: server: operation timed out\n\
                 For a server on another machine, setup tries only https. If the server \
                 uses plain http, give its full address, such as http://10.29.31.2:17599/mcp"
            ),
            "{error}"
        );
        assert_eq!(steps.checked(), [format!("address {https}")]);

        let https = "https://127.0.0.1:17599/mcp";
        let steps = Fake {
            unanswered: vec![https],
            ..Fake::default()
        };
        let answers = Answers {
            url: Some("127.0.0.1:17599".into()),
            ..client_flags()
        };
        let error = run(&answers, "0.4.0", "/mcp", &Script::default(), &steps)
            .expect_err("nothing answers")
            .to_string();
        assert!(
            error.ends_with("\nproblem: server: operation timed out"),
            "{error}"
        );
        assert!(!error.contains("http://"), "{error}");
        assert_eq!(steps.checked(), [format!("address {https}")]);
    }

    /// When neither address answers for a host on this machine with no
    /// https, each is said with its problem, and the question is asked
    /// again.
    #[test]
    fn a_host_on_this_machine_where_nothing_answers_names_each_address_tried() {
        let ask = Script::with(vec![
            Reply::Text("127.0.0.1:7421"),
            Reply::Text("https://kkt.tail1234.ts.net/mcp"),
        ]);
        // Nothing listens there: the http address is refused as the https
        // one was, and its line says so the same way (N2).
        let steps = Fake {
            no_https: vec!["https://127.0.0.1:7421/mcp", "http://127.0.0.1:7421/mcp"],
            ..Fake::default()
        };
        let answers = Answers {
            url: None,
            ..client_flags()
        };
        let record = run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(record.url, "https://kkt.tail1234.ts.net/mcp");
        assert_eq!(
            ask.told.borrow()[0],
            "That address did not work:\n\
             https://127.0.0.1:7421/mcp: problem: server: nothing listens there\n\
             http://127.0.0.1:7421/mcp: problem: server: nothing listens there"
        );
    }

    /// A host and port holding a password or a token is refused by the
    /// address rule before any server is asked, and what is said never
    /// repeats it, as with a full address.
    #[test]
    fn a_host_and_port_with_a_secret_is_refused_without_repeating_it() {
        for given in [
            "kkt:hunter2@kkt.example",
            "kkt.example/mcp?token=hunter2",
            "127.0.0.1:7420/mcp#hunter2",
        ] {
            // Given as a flag.
            let steps = Fake::default();
            let answers = Answers {
                url: Some(given.into()),
                ..client_flags()
            };
            let error = run(&answers, "0.4.0", "/mcp", &Script::default(), &steps)
                .expect_err("refused")
                .to_string();
            assert!(!error.contains("hunter2"), "{error}");
            assert!(error.contains("put credentials in the key file"), "{error}");
            assert!(steps.checked().is_empty(), "{given}");

            // Typed in answer to the question.
            let ask = Script::with(vec![
                Reply::Text(given),
                Reply::Text("https://kkt.tail1234.ts.net/mcp"),
            ]);
            let steps = Fake::default();
            let answers = Answers {
                url: None,
                ..client_flags()
            };
            run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
            let told = ask.told.borrow();
            assert!(told.iter().all(|t| !t.contains("hunter2")), "{told:?}");
            assert_eq!(
                steps.checked()[0],
                "address https://kkt.tail1234.ts.net/mcp"
            );
        }
    }

    /// A machine whose record names a server offers that server's address,
    /// not the local one, and Enter keeps it as it is (#700).
    #[test]
    fn client_setup_offers_the_recorded_servers_address() {
        let earlier = Record {
            mode: Mode::Client,
            written_by: "1.0.0".into(),
            url: "https://kkt.other.ts.net/mcp".into(),
            key_file: Some("/keys/other".into()),
            clients: None,
        };
        let ask = Script::with(vec![Reply::Enter]);
        let steps = Fake {
            earlier: Some(Ok(earlier)),
            ..Fake::default()
        };
        let answers = Answers {
            url: None,
            ..client_flags()
        };
        let record = run(&answers, "1.0.1", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(record.url, "https://kkt.other.ts.net/mcp");
        assert_eq!(steps.checked()[0], "address https://kkt.other.ts.net/mcp");
        // A full address is used as given, so nothing is said about it.
        assert!(
            !ask.told.borrow().iter().any(|t| t.starts_with("Using")),
            "{:?}",
            ask.told.borrow()
        );
    }

    #[test]
    fn a_rejected_key_is_asked_for_again_and_only_the_accepted_one_staged() {
        const OTHER: &str = "zyxwvutsrqponmlkjihgfedcba9876543210";
        let ask = Script::with(vec![Reply::Text(OTHER), Reply::Text(KEY)]);
        let steps = Fake {
            bad_keys: vec![format!("typed {OTHER}")],
            ..Fake::default()
        };
        let answers = Answers {
            key_file: None,
            ..client_flags()
        };
        run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(*ask.asked.borrow(), ["--key-file", "--key-file"]);
        assert_eq!(
            ask.told.borrow()[0],
            "The server did not accept that key:\nproblem: key accepted: server returned 401"
        );
        assert_eq!(steps.done()[0], format!("stage key {KEY}"));
        assert!(!steps.done().iter().any(|d| d.contains(OTHER)));
    }

    #[test]
    fn no_key_is_checked_too_and_asked_for_again_when_the_server_wants_one() {
        let ask = Script::with(vec![Reply::Text(""), Reply::Text(KEY)]);
        let steps = Fake {
            bad_keys: vec!["none".into()],
            ..Fake::default()
        };
        let answers = Answers {
            key_file: None,
            ..client_flags()
        };
        let record = run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert!(record.key_file.is_some());
        assert_eq!(*ask.asked.borrow(), ["--key-file", "--key-file"]);
    }

    #[test]
    fn an_address_that_stops_working_is_asked_for_again_not_the_key() {
        let ask = Script::with(vec![
            Reply::Text("https://kkt.flaky.ts.net/mcp"),
            Reply::Text(KEY),
            Reply::Text("https://kkt.tail1234.ts.net/mcp"),
            Reply::Text(KEY),
        ]);
        let steps = Fake {
            flaky: Some("https://kkt.flaky.ts.net/mcp"),
            ..Fake::default()
        };
        let answers = Answers {
            url: None,
            key_file: None,
            ..client_flags()
        };
        let record = run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(record.url, "https://kkt.tail1234.ts.net/mcp");
        assert_eq!(
            *ask.asked.borrow(),
            ["--url", "--key-file", "--url", "--key-file"]
        );
        assert_eq!(
            ask.told.borrow()[0],
            "That address no longer works:\nproblem: server: connection refused"
        );
    }

    #[test]
    fn unattended_a_failed_key_check_with_a_failing_address_names_the_url() {
        let steps = Fake {
            flaky: Some("https://kkt.tail1234.ts.net/mcp"),
            ..Fake::default()
        };
        let error = run(&client_flags(), "0.4.0", "/mcp", &Script::default(), &steps)
            .expect_err("flaky")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "the answer given with --url did not pass its check, so nothing was changed:\nproblem: server: connection refused"
        );
        assert!(error.contains("given with --url"), "{error}");
        assert!(!error.contains("--key-file"), "{error}");
        assert!(steps.done().is_empty(), "{:?}", steps.done());
    }

    #[test]
    fn unattended_a_wrong_address_fails_at_once_naming_the_flag() {
        let steps = Fake {
            bad_addresses: vec!["https://kkt.tail1234.ts.net/mcp"],
            ..Fake::default()
        };
        let error = run(&client_flags(), "0.4.0", "/mcp", &Script::default(), &steps)
            .expect_err("bad address")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "the answer given with --url did not pass its check, so nothing was changed:\nproblem: server: connection refused"
        );
        assert!(error.contains("--url"), "{error}");
        assert!(error.contains("connection refused"), "{error}");
        assert_eq!(steps.checked(), ["address https://kkt.tail1234.ts.net/mcp"]);
        assert!(steps.done().is_empty(), "{:?}", steps.done());
    }

    #[test]
    fn unattended_a_rejected_key_file_fails_at_once_naming_the_flag() {
        let steps = Fake {
            bad_keys: vec!["file /keys/kkt".into()],
            ..Fake::default()
        };
        let error = run(&client_flags(), "0.4.0", "/mcp", &Script::default(), &steps)
            .expect_err("bad key")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "the answer given with --key-file did not pass its check, so nothing was changed:\nproblem: key accepted: server returned 401"
        );
        assert!(error.contains("--key-file"), "{error}");
        assert!(error.contains("401"), "{error}");
        assert!(steps.done().is_empty(), "{:?}", steps.done());
    }

    #[test]
    fn a_client_machine_with_no_key_saves_none() {
        let ask = Script::with(vec![Reply::Text("   ")]);
        let steps = Fake::default();
        let answers = Answers {
            key_file: None,
            clients: Some(Vec::new()),
            ..client_flags()
        };
        let record = run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(record.key_file, None);
        assert!(!steps.done().iter().any(|d| d.contains("key")));
    }

    #[test]
    fn an_address_that_is_not_a_url_is_refused_before_anything_changes() {
        let steps = Fake::default();
        let answers = Answers {
            url: Some("ftp://kkt.example".into()),
            ..client_flags()
        };
        let error = run(&answers, "0.4.0", "/mcp", &Script::default(), &steps)
            .expect_err("bad url")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "the answer given with --url did not pass its check, so nothing was changed:\nURL must be an absolute http:// or https:// address"
        );
        assert!(error.contains("--url"), "{error}");
        assert!(error.contains("http:// or https://"), "{error}");
        assert!(steps.checked().is_empty());
        assert!(steps.done().is_empty());
    }

    #[test]
    fn a_client_that_fails_to_connect_leaves_the_record_unwritten() {
        let steps = Fake {
            fail_connect: Some(Client::ClaudeCode),
            ..Fake::default()
        };
        let answers = Answers {
            clients: Some(vec![Client::ClaudeCode, Client::Codex]),
            ..client_flags()
        };
        let ask = Script::default();
        let error = run(&answers, "0.4.0", "/mcp", &ask, &steps)
            .expect_err("one failed")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "could not connect Claude Code, so nothing was recorded; fix that and run `kkt setup` again"
        );
        assert!(error.contains("Claude Code"), "{error}");
        assert!(error.contains("nothing was recorded"), "{error}");
        // The others are still tried, so one run shows every problem.
        assert_eq!(
            steps
                .done()
                .iter()
                .filter(|d| d.starts_with("connect"))
                .count(),
            2
        );
        assert!(!steps.recorded());
        assert!(
            ask.told
                .borrow()
                .iter()
                .any(|t| t == "Could not connect Claude Code: bad config file")
        );
    }

    #[test]
    fn problems_found_by_doctor_stop_setup_before_clients_or_the_record() {
        let steps = Fake {
            fail_doctor: true,
            ..Fake::default()
        };
        let ask = Script::default();
        let error = run(&client_flags(), "0.4.0", "/mcp", &ask, &steps)
            .expect_err("doctor")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "the connection check found problems (see the fixes above), so nothing was recorded; fix that and run `kkt setup` again"
        );
        assert!(error.contains("nothing was recorded"), "{error}");
        assert_eq!(steps.done(), ["doctor"]);
        assert!(
            ask.told
                .borrow()
                .iter()
                .any(|t| t == "problem: key rejected")
        );
    }

    /// Docker over Tailscale with no other host names, no clients and no
    /// admin key.
    fn docker_flags() -> Answers {
        Answers {
            purpose: Some(Purpose::Docker),
            tailscale: Some(true),
            allow_hosts: Some(Vec::new()),
            clients: Some(Vec::new()),
            allow_kkt: Some(false),
            admin_key: Some(false),
            lanes: Some(None),
            ..Answers::default()
        }
    }

    /// What an earlier Docker setup that stopped after installing noted.
    fn left_over() -> Unfinished {
        Unfinished {
            purpose: Purpose::Docker,
            tailscale: true,
            clients: Vec::new(),
            tailscale_login: Some(default_login()),
            record: Some(Record {
                mode: Mode::Docker(DockerSetup {
                    folder: "/home/sam/.local/share/kashkeshet/docker".into(),
                    tailscale: true,
                    hostname: Some("kkt".into()),
                    tailnet: Some("tail1234.ts.net".into()),
                }),
                written_by: "0.4.0".into(),
                url: "https://kkt.tail1234.ts.net/mcp".into(),
                key_file: Some("/home/sam/.config/kkt/docker-access-key".into()),
                clients: None,
            }),
            allow_hosts: Vec::new(),
        }
    }

    /// The Tailscale login when no `--ts-*` flags are given.
    fn default_login() -> TailscaleLogin {
        TailscaleLogin {
            hostname: "kkt".into(),
            auth_key_file: None,
        }
    }

    fn with_left_over(steps: Fake) -> Fake {
        *steps.unfinished.borrow_mut() = Some(left_over());
        steps
    }

    #[test]
    fn a_failed_check_tried_again_that_passes_is_recorded() {
        let ask = Script::with(vec![Reply::Confirm(true)]);
        let steps = Fake {
            fail_once: RefCell::new(vec!["doctor"]),
            ..Fake::default()
        };
        let record = run(&docker_flags(), "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert!(matches!(record.mode, Mode::Docker(_)));
        assert_eq!(*ask.asked.borrow(), ["Try again?"]);
        assert_eq!(*ask.defaults.borrow(), [Some(true)]);
        assert_eq!(
            steps.done(),
            [
                "note unfinished docker begun",
                "install docker tailscale=true",
                "note unfinished docker installed https://kkt.tail1234.ts.net/mcp",
                "doctor",
                "doctor",
                "record docker https://kkt.tail1234.ts.net/mcp",
                "forget unfinished"
            ]
        );
        assert_eq!(
            ask.told.borrow()[0],
            "The connection check did not work:\nproblem: key rejected"
        );
    }

    #[test]
    fn with_no_terminal_a_failed_check_ends_setup_and_says_what_is_installed() {
        let ask = Script::default();
        let steps = Fake {
            fail_once: RefCell::new(vec!["doctor"]),
            ..Fake::default()
        };
        let error = run(&docker_flags(), "0.4.0", "/mcp", &ask, &steps)
            .expect_err("no retry")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "the connection check found problems (see the fixes above), so nothing was recorded.\nAn earlier `kkt setup` installed a server here in Docker, from /home/sam/.local/share/kashkeshet/docker, for clients at https://kkt.tail1234.ts.net/mcp, but stopped before recording it. Until then, `kkt upgrade` and `kkt uninstall` do not manage it. Run `kkt setup` again to finish: it continues from the connection check."
        );
        assert!(ask.asked.borrow().is_empty());
        assert!(error.contains("nothing was recorded"), "{error}");
        assert!(
            error.contains(
                "installed a server here in Docker, from /home/sam/.local/share/kashkeshet/docker"
            ),
            "{error}"
        );
        assert!(
            error.contains("continues from the connection check"),
            "{error}"
        );
        assert!(
            ask.told
                .borrow()
                .iter()
                .any(|t| t == "problem: key rejected")
        );
        assert!(!steps.recorded());
        // The note stays for the next run.
        assert!(steps.unfinished.borrow().is_some());
    }

    #[test]
    fn a_failed_install_tried_again_installs_again() {
        let ask = Script::with(vec![Reply::Confirm(true)]);
        let steps = Fake {
            fail_once: RefCell::new(vec!["install"]),
            ..Fake::default()
        };
        let answers = Answers {
            purpose: Some(Purpose::Service),
            ..docker_flags()
        };
        run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(
            steps.done()[..4],
            [
                "note unfinished service begun",
                "install service tailscale=true",
                "install service tailscale=true",
                "note unfinished service installed http://127.0.0.1:7420/mcp"
            ]
        );
    }

    #[test]
    fn a_client_that_fails_to_connect_is_tried_again_without_redoing_the_server() {
        let ask = Script::with(vec![Reply::Confirm(true)]);
        let steps = Fake {
            fail_once: RefCell::new(vec!["claude-code"]),
            ..Fake::default()
        };
        let answers = Answers {
            clients: Some(vec![Client::ClaudeCode, Client::Codex]),
            ..docker_flags()
        };
        run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        let key = "key=/home/sam/.config/kkt/docker-access-key";
        assert_eq!(
            steps.done(),
            [
                "note unfinished docker begun clients=claude-code,codex".to_string(),
                "install docker tailscale=true".into(),
                "note unfinished docker installed https://kkt.tail1234.ts.net/mcp \
                 clients=claude-code,codex"
                    .into(),
                "doctor".into(),
                format!("connect claude-code {key}"),
                format!("connect claude-code {key}"),
                format!("connect codex {key}"),
                "record docker https://kkt.tail1234.ts.net/mcp".into(),
                "forget unfinished".into(),
            ]
        );
        assert_eq!(*ask.asked.borrow(), ["Try again?"]);
    }

    #[test]
    fn a_client_not_tried_again_leaves_the_server_noted_as_unfinished() {
        let ask = Script::with(vec![Reply::Confirm(false)]);
        let steps = Fake {
            fail_connect: Some(Client::Codex),
            ..Fake::default()
        };
        let answers = Answers {
            clients: Some(vec![Client::Codex]),
            ..docker_flags()
        };
        let error = run(&answers, "0.4.0", "/mcp", &ask, &steps)
            .expect_err("declined")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "could not connect Codex, so nothing was recorded.\nAn earlier `kkt setup` installed a server here in Docker, from /home/sam/.local/share/kashkeshet/docker, for clients at https://kkt.tail1234.ts.net/mcp, but stopped before recording it. Until then, `kkt upgrade` and `kkt uninstall` do not manage it. Run `kkt setup` again to finish: it continues from the connection check."
        );
        assert!(error.starts_with("could not connect Codex"), "{error}");
        assert!(error.contains("Run `kkt setup` again to finish"), "{error}");
        assert!(!steps.recorded());
        assert!(steps.unfinished.borrow().is_some());
    }

    #[test]
    fn setup_after_a_stopped_docker_setup_continues_without_installing_or_asking_again() {
        let ask = Script::with(vec![Reply::Confirm(true)]);
        let steps = with_left_over(Fake::default());
        let record = run(&Answers::default(), "0.4.1", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(Some(record), left_over().record);
        assert_eq!(*ask.asked.borrow(), ["Continue that setup?"]);
        assert_eq!(
            steps.done(),
            [
                "doctor",
                "record docker https://kkt.tail1234.ts.net/mcp",
                "forget unfinished"
            ]
        );
        assert!(
            ask.told.borrow()[0].starts_with(
                "An earlier `kkt setup` installed a server here in Docker, from \
                 /home/sam/.local/share/kashkeshet/docker"
            ),
            "{:?}",
            ask.told.borrow()
        );
    }

    #[test]
    fn without_a_terminal_the_same_flags_continue_a_stopped_setup() {
        let steps = with_left_over(Fake::default());
        run(&docker_flags(), "0.4.0", "/mcp", &Script::default(), &steps).expect("setup");
        assert_eq!(steps.done()[0], "doctor");
        assert!(!steps.done().iter().any(|d| d.starts_with("install")));
    }

    #[test]
    fn different_flags_start_a_stopped_setup_over() {
        for answers in [
            Answers {
                tailscale: Some(false),
                ..docker_flags()
            },
            Answers {
                allow_hosts: Some(vec!["host.docker.internal".into()]),
                ..docker_flags()
            },
        ] {
            let ask = Script::default();
            let steps = with_left_over(Fake::default());
            run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
            assert!(steps.done()[1].starts_with("install"), "{:?}", steps.done());
            assert!(
                ask.told.borrow()[1].contains("starts over"),
                "{:?}",
                ask.told.borrow()
            );
        }
    }

    #[test]
    fn declining_to_continue_asks_every_question_and_installs_again() {
        let ask = Script::with(vec![
            Reply::Confirm(false),
            Reply::Choose(0),
            Reply::Confirm(true),
            Reply::Confirm(false),
        ]);
        let steps = with_left_over(Fake::default());
        let answers = Answers {
            clients: Some(Vec::new()),
            admin_key: Some(false),
            lanes: Some(None),
            ..Answers::default()
        };
        run(&answers, "0.4.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(
            *ask.asked.borrow(),
            [
                "Continue that setup?",
                "--mode",
                "--tailscale or --no-tailscale",
                "--allow-host host.docker.internal, or --allow-host none"
            ]
        );
        assert_eq!(steps.done()[1], "install docker tailscale=true");
    }

    /// What an earlier service setup that stopped after installing noted.
    fn left_over_service() -> Unfinished {
        Unfinished {
            purpose: Purpose::Service,
            tailscale: false,
            clients: Vec::new(),
            tailscale_login: None,
            record: Some(Record {
                mode: Mode::Service { tailscale: false },
                written_by: "0.4.0".into(),
                url: "http://127.0.0.1:7420/mcp".into(),
                key_file: Some("/home/sam/.config/kkt/access-key".into()),
                clients: None,
            }),
            allow_hosts: Vec::new(),
        }
    }

    #[test]
    fn the_other_kind_of_server_is_refused_after_a_stopped_server_setup() {
        // A Docker install noted, then a service setup.
        let steps = with_left_over(Fake::default());
        let answers = Answers {
            purpose: Some(Purpose::Service),
            ..docker_flags()
        };
        let error = run(&answers, "0.8.0", "/mcp", &Script::default(), &steps)
            .expect_err("refused")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "An earlier `kkt setup` installed a server here in Docker, from /home/sam/.local/share/kashkeshet/docker, for clients at https://kkt.tail1234.ts.net/mcp, but stopped before recording it. Setting kkt up as a service instead would leave that server running with nothing to manage it, so nothing was changed. Run `kkt setup --mode docker` to finish that setup first; then `kkt uninstall` removes it, or `kkt switch <url>` points only this machine's clients at another server"
        );
        assert!(
            error.contains("installed a server here in Docker"),
            "{error}"
        );
        assert!(error.contains("nothing was changed"), "{error}");
        assert!(error.contains("kkt setup --mode docker"), "{error}");
        assert!(steps.done().is_empty(), "{:?}", steps.done());
        assert_eq!(*steps.unfinished.borrow(), Some(left_over()));

        // A service install noted, then a Docker setup.
        let steps = Fake::default();
        *steps.unfinished.borrow_mut() = Some(left_over_service());
        let error = run(&docker_flags(), "0.8.0", "/mcp", &Script::default(), &steps)
            .expect_err("refused")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "An earlier `kkt setup` installed a server here as a service, for clients at http://127.0.0.1:7420/mcp, but stopped before recording it. Setting kkt up in Docker instead would leave that server running with nothing to manage it, so nothing was changed. Run `kkt setup --mode service` to finish that setup first; then `kkt uninstall` removes it, or `kkt switch <url>` points only this machine's clients at another server"
        );
        assert!(
            error.contains("installed a server here as a service"),
            "{error}"
        );
        assert!(error.contains("kkt setup --mode service"), "{error}");
        assert!(steps.done().is_empty(), "{:?}", steps.done());
        assert_eq!(*steps.unfinished.borrow(), Some(left_over_service()));

        // At a terminal, declining to continue and then choosing the other
        // kind is refused too, before anything is installed.
        let steps = with_left_over(Fake::default());
        let ask = Script::with(vec![
            Reply::Confirm(false),
            Reply::Choose(1),
            Reply::Confirm(true),
            Reply::Confirm(false),
        ]);
        let answers = Answers {
            clients: Some(Vec::new()),
            admin_key: Some(false),
            lanes: Some(None),
            ..Answers::default()
        };
        let error = run(&answers, "0.8.0", "/mcp", &ask, &steps)
            .expect_err("refused")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "An earlier `kkt setup` installed a server here in Docker, from /home/sam/.local/share/kashkeshet/docker, for clients at https://kkt.tail1234.ts.net/mcp, but stopped before recording it. Setting kkt up as a service instead would leave that server running with nothing to manage it, so nothing was changed. Run `kkt setup --mode docker` to finish that setup first; then `kkt uninstall` removes it, or `kkt switch <url>` points only this machine's clients at another server"
        );
        assert!(error.contains("nothing was changed"), "{error}");
        assert!(steps.done().is_empty(), "{:?}", steps.done());
    }

    #[test]
    fn the_other_kind_of_server_starts_over_after_a_stopped_install() {
        // An install that had not finished left no server to keep.
        let steps = Fake::default();
        *steps.unfinished.borrow_mut() = Some(Unfinished {
            record: None,
            ..left_over()
        });
        let answers = Answers {
            purpose: Some(Purpose::Service),
            ..docker_flags()
        };
        let record = run(&answers, "0.8.0", "/mcp", &Script::default(), &steps).expect("setup");
        assert!(matches!(record.mode, Mode::Service { .. }));
    }

    #[test]
    fn a_client_setup_after_a_stopped_server_setup_records_that_server() {
        for (noted, mode) in [(left_over(), "docker"), (left_over_service(), "service")] {
            let steps = Fake::default();
            *steps.unfinished.borrow_mut() = Some(noted.clone());
            let ask = Script::default();
            let answers = Answers {
                url: Some(OTHER.into()),
                ..client_flags()
            };
            let record = run(&answers, "0.8.0", "/mcp", &ask, &steps).expect("setup");
            let local = noted.record.expect("installed");
            assert_eq!(
                record,
                Record {
                    clients: Some(Server {
                        url: OTHER.into(),
                        key_file: Some("/keys/kkt".into()),
                    }),
                    ..local.clone()
                },
                "the server's record, as its install wrote it"
            );
            assert_eq!(
                steps.done(),
                [
                    "doctor",
                    "connect codex key=/keys/kkt",
                    format!("record {mode} {} clients={OTHER}", local.url).as_str(),
                    "forget unfinished",
                ]
            );
            assert!(steps.unfinished.borrow().is_none());
            assert!(
                told(&ask).contains("records that server too"),
                "{}",
                told(&ask)
            );
        }
    }

    #[test]
    fn a_failed_client_setup_after_a_stopped_server_setup_keeps_the_note() {
        let steps = with_left_over(Fake {
            fail_doctor: true,
            ..Fake::default()
        });
        let answers = Answers {
            url: Some(OTHER.into()),
            ..client_flags()
        };
        run(&answers, "0.8.0", "/mcp", &Script::default(), &steps).expect_err("check fails");
        assert!(!steps.recorded(), "{:?}", steps.done());
        assert_eq!(*steps.unfinished.borrow(), Some(left_over()));
    }

    #[test]
    fn yes_continues_a_stopped_setup_and_never_offers_to_try_a_failed_step_again() {
        // At a terminal with --yes: continuing is a yes; a failure ends setup
        // with no question.
        let ask = Script::with(Vec::new());
        let steps = with_left_over(Fake {
            fail_doctor: true,
            ..Fake::default()
        });
        let answers = Answers {
            yes: true,
            ..Answers::default()
        };
        let error = run(&answers, "0.4.0", "/mcp", &ask, &steps)
            .expect_err("fails")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "the connection check found problems (see the fixes above), so nothing was recorded.\nAn earlier `kkt setup` installed a server here in Docker, from /home/sam/.local/share/kashkeshet/docker, for clients at https://kkt.tail1234.ts.net/mcp, but stopped before recording it. Until then, `kkt upgrade` and `kkt uninstall` do not manage it. Run `kkt setup` again to finish: it continues from the connection check."
        );
        assert!(ask.asked.borrow().is_empty(), "{:?}", ask.asked.borrow());
        assert!(error.contains("nothing was recorded"), "{error}");
        assert_eq!(steps.done(), ["doctor"]);
        // The report is shown, since no offer to try again showed it.
        assert!(
            ask.told
                .borrow()
                .iter()
                .any(|t| t == "problem: key rejected")
        );
    }

    #[test]
    fn yes_at_a_terminal_does_not_offer_to_try_a_failed_install_or_client_again() {
        for (steps, failed) in [
            (
                Fake {
                    fail_install: true,
                    ..Fake::default()
                },
                "could not write",
            ),
            (
                Fake {
                    fail_connect: Some(Client::Codex),
                    ..Fake::default()
                },
                "could not connect Codex",
            ),
        ] {
            let ask = Script::with(Vec::new());
            let answers = Answers {
                yes: true,
                clients: Some(vec![Client::Codex]),
                ..docker_flags()
            };
            let error = run(&answers, "0.4.0", "/mcp", &ask, &steps)
                .expect_err("fails")
                .to_string();
            // Pinned exactly: what a person is told, in either case.
            assert!(["could not connect Codex, so nothing was recorded.\nAn earlier `kkt setup` installed a server here in Docker, from /home/sam/.local/share/kashkeshet/docker, for clients at https://kkt.tail1234.ts.net/mcp, but stopped before recording it. Until then, `kkt upgrade` and `kkt uninstall` do not manage it. Run `kkt setup` again to finish: it continues from the connection check.", "could not write /home/sam/.config/kkt/docker-access-key\nAn earlier `kkt setup` began to install a server here in Docker, but stopped before the install finished; parts of it may be running. Until then, `kkt upgrade` and `kkt uninstall` do not manage it. Run `kkt setup` again to finish: it continues from the install."].contains(&error.to_string().as_str()), "{error}");
            assert!(ask.asked.borrow().is_empty(), "{:?}", ask.asked.borrow());
            assert!(error.contains(failed), "{error}");
        }
    }

    #[test]
    fn a_resumed_setup_connects_the_clients_chosen_before_without_asking() {
        // Clients are found, and none are given as flags: without a terminal
        // the question would have no answer, and at one it was answered.
        for ask in [Script::default(), Script::with(vec![Reply::Confirm(true)])] {
            let steps = Fake {
                clients: vec![Client::ClaudeCode, Client::Codex],
                ..Fake::default()
            };
            *steps.unfinished.borrow_mut() = Some(Unfinished {
                clients: vec![Client::Codex],
                ..left_over()
            });
            run(&Answers::default(), "0.4.1", "/mcp", &ask, &steps).expect("setup");
            let asked = ask.asked.borrow().clone();
            assert!(!asked.contains(&"--clients".to_string()), "{asked:?}");
            assert_eq!(
                steps.done(),
                [
                    "doctor",
                    "connect codex key=/home/sam/.config/kkt/docker-access-key",
                    "record docker https://kkt.tail1234.ts.net/mcp",
                    "forget unfinished"
                ]
            );
        }
    }

    #[test]
    fn yes_on_resume_does_not_add_clients_declined_before() {
        let steps = Fake {
            clients: vec![Client::ClaudeCode, Client::Codex],
            ..Fake::default()
        };
        *steps.unfinished.borrow_mut() = Some(Unfinished {
            clients: vec![Client::Codex],
            ..left_over()
        });
        let answers = Answers {
            yes: true,
            ..Answers::default()
        };
        run(&answers, "0.4.1", "/mcp", &Script::default(), &steps).expect("setup");
        let connected: Vec<_> = steps
            .done()
            .into_iter()
            .filter(|d| d.starts_with("connect"))
            .collect();
        assert_eq!(
            connected,
            ["connect codex key=/home/sam/.config/kkt/docker-access-key"]
        );
    }

    #[test]
    fn clients_given_on_resume_replace_those_chosen_before() {
        let steps = with_left_over(Fake::default());
        let answers = Answers {
            clients: Some(vec![Client::ClaudeCode]),
            ..Answers::default()
        };
        run(&answers, "0.4.1", "/mcp", &Script::default(), &steps).expect("setup");
        assert_eq!(
            steps.done()[..3],
            [
                "note unfinished docker installed https://kkt.tail1234.ts.net/mcp \
                 clients=claude-code",
                "doctor",
                "connect claude-code key=/home/sam/.config/kkt/docker-access-key"
            ]
        );
    }

    #[test]
    fn an_install_that_fails_after_starting_the_server_is_noted_with_its_answers() {
        // The install starts the server, then fails, as when the access key
        // can't be saved.
        let ask = Script::default();
        let steps = Fake {
            fail_install: true,
            clients: vec![Client::Codex],
            ..Fake::default()
        };
        let answers = Answers {
            purpose: Some(Purpose::Docker),
            tailscale: Some(true),
            allow_hosts: Some(vec!["host.docker.internal".into()]),
            yes: true,
            ..Answers::default()
        };
        let error = run(&answers, "0.4.0", "/mcp", &ask, &steps)
            .expect_err("fails")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "could not write /home/sam/.config/kkt/docker-access-key\nAn earlier `kkt setup` began to install a server here in Docker, but stopped before the install finished; parts of it may be running. Until then, `kkt upgrade` and `kkt uninstall` do not manage it. Run `kkt setup` again to finish: it continues from the install."
        );
        assert!(
            error.contains("began to install a server here in Docker"),
            "{error}"
        );
        assert!(error.contains("continues from the install"), "{error}");
        assert_eq!(
            *steps.unfinished.borrow(),
            Some(Unfinished {
                purpose: Purpose::Docker,
                tailscale: true,
                allow_hosts: vec!["host.docker.internal".into()],
                clients: vec![Client::Codex],
                tailscale_login: Some(default_login()),
                record: None,
            })
        );
        assert!(!steps.recorded());
    }

    /// Docker over Tailscale with a Tailscale name and auth key file of its
    /// own, begun but not finished.
    fn begun_with_login() -> Unfinished {
        Unfinished {
            purpose: Purpose::Docker,
            tailscale: true,
            allow_hosts: Vec::new(),
            clients: Vec::new(),
            tailscale_login: Some(TailscaleLogin {
                hostname: "kkt-work".into(),
                auth_key_file: Some("/home/sam/tailscale-key".into()),
            }),
            record: None,
        }
    }

    #[test]
    fn a_failed_install_notes_the_tailscale_name_and_key_file_given() {
        let steps = Fake {
            fail_install: true,
            ..Fake::default()
        };
        let answers = Answers {
            ts_hostname: Some("kkt-work".into()),
            ts_authkey_file: Some("/home/sam/tailscale-key".into()),
            ..docker_flags()
        };
        run(&answers, "0.4.0", "/mcp", &Script::default(), &steps).expect_err("fails");
        assert_eq!(*steps.unfinished.borrow(), Some(begun_with_login()));
        assert_eq!(
            steps.done()[1],
            "install docker tailscale=true hostname=kkt-work authkey=/home/sam/tailscale-key"
        );
    }

    #[test]
    fn setup_after_a_failed_install_keeps_the_tailscale_name_and_key_file() {
        for answers in [
            Answers::default(),
            Answers {
                ts_hostname: Some("kkt-work".into()),
                ts_authkey_file: Some("/home/sam/tailscale-key".into()),
                ..docker_flags()
            },
        ] {
            let steps = Fake::default();
            *steps.unfinished.borrow_mut() = Some(begun_with_login());
            let ask = Script::default();
            run(&answers, "0.4.1", "/mcp", &ask, &steps).expect("setup");
            assert_eq!(
                steps.done()[0],
                "install docker tailscale=true hostname=kkt-work authkey=/home/sam/tailscale-key"
            );
            assert!(
                ask.told
                    .borrow()
                    .contains(&"Continuing from the install.".to_string())
            );
        }
    }

    #[test]
    fn a_different_tailscale_name_or_key_file_starts_a_failed_install_over() {
        for answers in [
            Answers {
                ts_hostname: Some("kkt-home".into()),
                ..Answers::default()
            },
            Answers {
                ts_authkey_file: Some("/home/sam/other-key".into()),
                ..Answers::default()
            },
        ] {
            let steps = Fake::default();
            *steps.unfinished.borrow_mut() = Some(begun_with_login());
            // Not continued, so it asks again: Docker, over Tailscale.
            let ask = Script::with(vec![Reply::Choose(0), Reply::Confirm(true)]);
            let answers = Answers {
                allow_hosts: Some(Vec::new()),
                clients: Some(Vec::new()),
                admin_key: Some(false),
                lanes: Some(None),
                ..answers
            };
            run(&answers, "0.4.1", "/mcp", &ask, &steps).expect("setup");
            assert!(
                ask.told.borrow().iter().any(|t| t.contains("starts over")),
                "{:?}",
                ask.told.borrow()
            );
            assert_eq!(steps.done()[0], "note unfinished docker begun");
        }
    }

    fn lanes_flag(folder: &str) -> Answers {
        Answers {
            lanes: Some(Some(folder.into())),
            ..docker_flags()
        }
    }

    #[test]
    fn lanes_given_are_checked_first_and_imported_once_the_setup_is_recorded() {
        let (ask, steps) = (Script::default(), Fake::default());
        run(
            &lanes_flag("/home/sam/lanes"),
            "0.8.0",
            "/mcp",
            &ask,
            &steps,
        )
        .expect("setup");
        assert_eq!(steps.checked(), ["lanes /home/sam/lanes for Docker"]);
        assert_eq!(
            steps.done(),
            [
                "note unfinished docker begun",
                "install docker tailscale=true",
                "note unfinished docker installed https://kkt.tail1234.ts.net/mcp",
                "doctor",
                "record docker https://kkt.tail1234.ts.net/mcp",
                "forget unfinished",
                "import lanes /home/sam/lanes into docker"
            ]
        );
        let told = ask.told.borrow();
        assert!(
            told.iter().any(|t| t
                == "Found 2 lanes in /home/sam/lanes; setup imports them once the server is \
                    set up."),
            "{told:?}"
        );
        assert_eq!(
            told.last().map(String::as_str),
            Some("created reviewer (version 1)")
        );
    }

    #[test]
    fn a_wrong_lanes_folder_given_stops_setup_before_anything_changes() {
        let steps = Fake {
            bad_lanes: vec!["/home/sam/lanes"],
            ..Fake::default()
        };
        let error = run(
            &lanes_flag("/home/sam/lanes"),
            "0.8.0",
            "/mcp",
            &Script::default(),
            &steps,
        )
        .expect_err("refused")
        .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "the answer given with --lanes did not pass its check, so nothing was changed:\n/home/sam/lanes/reviewer.md: the header has no name: line"
        );
        assert!(error.contains("--lanes"), "{error}");
        assert!(
            error.contains("reviewer.md: the header has no name"),
            "{error}"
        );
        assert!(steps.done().is_empty(), "{:?}", steps.done());
    }

    #[test]
    fn a_new_server_set_up_at_a_terminal_is_not_asked_about_lanes() {
        // At a terminal, with no replies to give: any question fails setup.
        let ask = Script::with(Vec::new());
        let steps = Fake::default();
        let answers = Answers {
            lanes: None,
            ..docker_flags()
        };
        run(&answers, "0.8.0", "/mcp", &ask, &steps).expect("setup");
        assert!(ask.asked.borrow().is_empty(), "{:?}", ask.asked.borrow());
        assert!(steps.checked().is_empty(), "{:?}", steps.checked());
        assert!(!steps.done().iter().any(|d| d.starts_with("import lanes")));
    }

    #[test]
    fn lanes_are_refused_for_a_client() {
        let steps = Fake::default();
        let answers = Answers {
            lanes: Some(Some("/home/sam/lanes".into())),
            ..client_flags()
        };
        let error = run(&answers, "0.8.0", "/mcp", &Script::default(), &steps)
            .expect_err("refused")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "--lanes is for a server: run `kkt lanes import` on the machine where it runs"
        );
        assert!(error.contains("--lanes is for a server"), "{error}");
        assert!(steps.done().is_empty(), "{:?}", steps.done());
        // A client setup is not asked about lanes.
        let ask = Script::with(vec![Reply::Choose(2), Reply::Enter, Reply::Enter]);
        let steps = Fake::default();
        run(&Answers::default(), "0.8.0", "/mcp", &ask, &steps).expect("client setup");
        assert!(!ask.asked.borrow().iter().any(|a| a == "--lanes"));
    }

    #[test]
    fn a_failed_import_leaves_the_setup_recorded_and_says_how_to_import() {
        let steps = Fake {
            fail_once: RefCell::new(vec!["lanes"]),
            ..Fake::default()
        };
        let error = run(
            &lanes_flag("/home/sam/lanes"),
            "0.8.0",
            "/mcp",
            &Script::default(),
            &steps,
        )
        .expect_err("import failed")
        .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "lane reviewer: the lane needs instructions\nThe setup is recorded, but the lanes were not imported; import them with `kkt lanes import /home/sam/lanes`"
        );
        assert!(error.contains("needs instructions"), "{error}");
        assert!(
            error.contains("The setup is recorded, but the lanes were not imported"),
            "{error}"
        );
        assert!(
            error.contains("kkt lanes import /home/sam/lanes"),
            "{error}"
        );
        assert!(steps.recorded());
        assert!(steps.unfinished.borrow().is_none());
    }

    #[test]
    fn a_failed_import_tried_again_at_a_terminal_imports() {
        let ask = Script::with(vec![Reply::Confirm(true)]);
        let steps = Fake {
            fail_once: RefCell::new(vec!["lanes"]),
            ..Fake::default()
        };
        run(
            &lanes_flag("/home/sam/lanes"),
            "0.8.0",
            "/mcp",
            &ask,
            &steps,
        )
        .expect("setup");
        assert_eq!(*ask.asked.borrow(), ["Try again?"]);
        let imports = steps
            .done()
            .iter()
            .filter(|d| d.starts_with("import lanes"))
            .count();
        assert_eq!(imports, 2);
    }

    #[test]
    fn lanes_given_when_continuing_or_adopting_are_imported_without_asking() {
        let ask = Script::default();
        let steps = with_left_over(Fake::default());
        let answers = Answers {
            lanes: Some(Some("/home/sam/lanes".into())),
            ..Answers::default()
        };
        run(&answers, "0.8.0", "/mcp", &ask, &steps).expect("continued");
        // Checked against the kind of server being continued.
        assert_eq!(steps.checked(), ["lanes /home/sam/lanes for Docker"]);
        assert_eq!(
            steps.done().last().map(String::as_str),
            Some("import lanes /home/sam/lanes into docker")
        );

        // Continuing asks nothing about lanes: without the flag, none.
        let ask = Script::with(vec![Reply::Confirm(true)]);
        let steps = with_left_over(Fake::default());
        run(&Answers::default(), "0.8.0", "/mcp", &ask, &steps).expect("continued");
        assert_eq!(*ask.asked.borrow(), ["Continue that setup?"]);
        assert!(!steps.done().iter().any(|d| d.starts_with("import lanes")));

        // Adopting a server installs nothing, but imports the lanes given.
        let steps = with_found(Ok(found_docker()));
        let answers = Answers {
            adopt: true,
            clients: Some(Vec::new()),
            lanes: Some(Some("/home/sam/lanes".into())),
            ..Answers::default()
        };
        run(&answers, "0.8.0", "/mcp", &Script::default(), &steps).expect("adopted");
        assert_eq!(steps.checked(), ["lanes /home/sam/lanes for Docker"]);
        let done = steps.done();
        assert!(!done.iter().any(|d| d.starts_with("install")), "{done:?}");
        assert_eq!(
            done.last().map(String::as_str),
            Some("import lanes /home/sam/lanes into docker")
        );
    }

    #[test]
    fn setup_after_a_failed_install_installs_again_with_the_same_answers_and_clients() {
        let steps = Fake {
            clients: vec![Client::ClaudeCode, Client::Codex],
            ..Fake::default()
        };
        *steps.unfinished.borrow_mut() = Some(Unfinished {
            purpose: Purpose::Docker,
            tailscale: true,
            allow_hosts: vec!["host.docker.internal".into()],
            clients: vec![Client::Codex],
            tailscale_login: Some(default_login()),
            record: None,
        });
        let ask = Script::default();
        let record = run(&Answers::default(), "0.4.1", "/mcp", &ask, &steps).expect("setup");
        assert!(matches!(record.mode, Mode::Docker(_)));
        assert!(ask.asked.borrow().is_empty());
        assert!(
            ask.told
                .borrow()
                .contains(&"Continuing from the install.".to_string())
        );
        assert_eq!(
            steps.done(),
            [
                "install docker tailscale=true hosts=host.docker.internal",
                "note unfinished docker installed https://kkt.tail1234.ts.net/mcp clients=codex",
                "doctor",
                "connect codex key=/home/sam/.config/kkt/docker-access-key",
                "record docker https://kkt.tail1234.ts.net/mcp",
                "forget unfinished"
            ]
        );
    }

    /// A Docker over Tailscale server as kkt 0.4.1 left one: set up, but
    /// stopped before recording it.
    fn found_docker() -> Unrecorded {
        Unrecorded {
            mode: Mode::Docker(DockerSetup {
                folder: "/home/sam/.local/share/kashkeshet/docker".into(),
                tailscale: true,
                hostname: Some("kkt".into()),
                tailnet: Some("tail1234.ts.net".into()),
            }),
            url: "https://kkt.tail1234.ts.net/mcp".into(),
            key_file: Some("/home/sam/.config/kkt/docker-access-key".into()),
        }
    }

    fn with_found(found: Result<Unrecorded, String>) -> Fake {
        Fake {
            unrecorded: Some(found),
            ..Fake::default()
        }
    }

    const ADOPTED: [&str; 3] = [
        "record docker https://kkt.tail1234.ts.net/mcp",
        "doctor",
        "forget unfinished",
    ];

    #[test]
    fn at_a_terminal_a_server_with_no_record_is_recorded_without_installing() {
        let ask = Script::with(vec![
            Reply::Confirm(true),
            Reply::Confirm(true),
            Reply::Enter,
        ]);
        let steps = Fake {
            clients: vec![Client::Codex],
            ..with_found(Ok(found_docker()))
        };
        let record = run(&Answers::default(), "0.5.1", "/mcp", &ask, &steps).expect("setup");
        // What setup 0.4.2 would have written, by this version.
        let mut expected = left_over().record.expect("record");
        expected.written_by = "0.5.1".into();
        assert_eq!(record, expected);
        assert_eq!(
            *ask.asked.borrow(),
            ["--adopt", "--clients", "--allow-kkt or --no-allow-kkt"]
        );
        assert_eq!(
            *ask.defaults.borrow(),
            [Some(true), Some(true), Some(false)]
        );
        // Recorded first, then checked; nothing installed, no login.
        assert_eq!(
            steps.done(),
            [
                "record docker https://kkt.tail1234.ts.net/mcp",
                "doctor",
                "connect codex key=/home/sam/.config/kkt/docker-access-key",
                "forget unfinished"
            ]
        );
    }

    #[test]
    fn the_adopt_question_names_what_was_found() {
        struct Asked(RefCell<Vec<String>>);
        impl Ask for Asked {
            fn interactive(&self) -> bool {
                true
            }
            fn choose(&self, _: Question, _: &[&str], _: usize) -> Result<usize, AskError> {
                panic!("no choice expected")
            }
            fn confirm(&self, question: Question) -> Result<bool, AskError> {
                // Shown as [Y/n]: Enter adopts.
                assert_eq!(question.default, Some(true), "{}", question.text);
                self.0.borrow_mut().push(question.text.to_string());
                Ok(true)
            }
            fn text(&self, _: Question, _: &str) -> Result<String, AskError> {
                panic!("no text expected")
            }
            fn tell(&self, _: &str) {}
        }
        let ask = Asked(RefCell::new(Vec::new()));
        let steps = with_found(Ok(found_docker()));
        run(&Answers::default(), "0.5.1", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(
            *ask.0.borrow(),
            [
                "Found a kkt server in Docker from /home/sam/.local/share/kashkeshet/docker, \
                 for clients at https://kkt.tail1234.ts.net/mcp, not recorded. Record it and \
                 continue?"
            ]
        );
    }

    #[test]
    fn declining_to_adopt_sets_up_as_usual() {
        let ask = Script::with(vec![Reply::Confirm(false)]);
        let steps = with_found(Ok(found_docker()));
        run(&docker_flags(), "0.5.1", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(*ask.asked.borrow(), ["--adopt"]);
        assert_eq!(steps.done()[1], "install docker tailscale=true");
    }

    #[test]
    fn without_a_terminal_setup_adopts_only_with_the_flag() {
        // No flags: the first question fails, and nothing is recorded.
        let steps = with_found(Ok(found_docker()));
        let error = run(&Answers::default(), "0.5.1", "/mcp", &Refusing, &steps)
            .expect_err("unanswered")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "no terminal to ask what this machine is for; pass --mode"
        );
        assert!(error.contains("--mode"), "{error}");
        assert!(steps.done().is_empty(), "{:?}", steps.done());

        // Every answer given but --adopt: it is named, and setup goes on as
        // before this version.
        let ask = Script::default();
        let steps = with_found(Ok(found_docker()));
        run(&docker_flags(), "0.5.1", "/mcp", &ask, &steps).expect("setup");
        assert!(
            ask.told
                .borrow()
                .iter()
                .any(|t| t.contains("run `kkt setup --adopt`")),
            "{:?}",
            ask.told.borrow()
        );
        assert_eq!(steps.done()[1], "install docker tailscale=true");

        let ask = Script::default();
        let steps = with_found(Ok(found_docker()));
        let answers = Answers {
            adopt: true,
            clients: Some(Vec::new()),
            ..Answers::default()
        };
        let record = run(&answers, "0.5.1", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(record.url, "https://kkt.tail1234.ts.net/mcp");
        assert!(ask.asked.borrow().is_empty());
        assert_eq!(steps.done(), ADOPTED);
    }

    #[test]
    fn a_failed_check_after_adopting_keeps_the_record_and_says_how_to_go_on() {
        let steps = Fake {
            fail_doctor: true,
            ..with_found(Ok(found_docker()))
        };
        let answers = Answers {
            adopt: true,
            clients: Some(vec![Client::Codex]),
            ..Answers::default()
        };
        let error = run(&answers, "0.5.1", "/mcp", &Script::default(), &steps)
            .expect_err("check")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "the connection check found problems (see the fixes above), so setup stopped there.\nThe server is recorded, so `kkt status` and `kkt upgrade` manage it. For a server set up by an older kkt, `kkt upgrade` may fix the problem; then connect clients with `kkt connect <client> --write`."
        );
        assert!(error.contains("so setup stopped there"), "{error}");
        assert!(!error.contains("nothing was recorded"), "{error}");
        assert!(error.contains("The server is recorded"), "{error}");
        assert!(error.contains("`kkt upgrade`"), "{error}");
        assert_eq!(
            steps.done(),
            ["record docker https://kkt.tail1234.ts.net/mcp", "doctor"]
        );
    }

    #[test]
    fn adopt_with_nothing_to_adopt_changes_nothing() {
        let answers = Answers {
            adopt: true,
            ..docker_flags()
        };
        let steps = Fake::default();
        let error = run(&answers, "0.5.1", "/mcp", &Script::default(), &steps)
            .expect_err("none")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "--adopt: no kkt server without a setup record was found here"
        );
        assert!(
            error.contains("no kkt server without a setup record"),
            "{error}"
        );
        assert!(steps.done().is_empty());

        let missing = "Found a kkt server in Docker from /srv, not recorded, but its Tailscale \
                       login never finished, so its address is not known.";
        let steps = with_found(Err(missing.into()));
        let error = run(&answers, "0.5.1", "/mcp", &Script::default(), &steps)
            .expect_err("unread")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "--adopt: Found a kkt server in Docker from /srv, not recorded, but its Tailscale login never finished, so its address is not known."
        );
        assert_eq!(error, format!("--adopt: {missing}"));
        assert!(steps.done().is_empty());
    }

    #[test]
    fn a_server_that_cannot_be_read_is_named_and_setup_goes_on_as_usual() {
        let missing = "Found a kkt server in Docker from /srv, not recorded, but its Tailscale \
                       login never finished, so its address is not known.";
        let ask = Script::default();
        let steps = with_found(Err(missing.into()));
        run(&docker_flags(), "0.5.1", "/mcp", &ask, &steps).expect("setup");
        assert!(
            ask.told.borrow()[0].starts_with(missing),
            "{:?}",
            ask.told.borrow()
        );
        assert_eq!(steps.done()[1], "install docker tailscale=true");
    }

    #[test]
    fn answers_that_differ_from_the_server_found_are_not_taken_for_adopting_it() {
        let service = Answers {
            purpose: Some(Purpose::Service),
            ..docker_flags()
        };
        let no_tailscale = Answers {
            tailscale: Some(false),
            ..docker_flags()
        };
        for answers in [service, no_tailscale] {
            // Not asked at a terminal: the answers say what to set up.
            let ask = Script::default();
            let steps = with_found(Ok(found_docker()));
            run(&answers, "0.5.1", "/mcp", &ask, &steps).expect("setup");
            assert!(ask.asked.borrow().is_empty());
            assert!(steps.done()[1].starts_with("install"), "{:?}", steps.done());

            let adopt = Answers {
                adopt: true,
                ..answers
            };
            let steps = with_found(Ok(found_docker()));
            let error = run(&adopt, "0.5.1", "/mcp", &Script::default(), &steps)
                .expect_err("differs")
                .to_string();
            // Pinned exactly: what a person is told.
            assert_eq!(
                error.to_string(),
                "--adopt: Found a kkt server in Docker from /home/sam/.local/share/kashkeshet/docker, for clients at https://kkt.tail1234.ts.net/mcp, not recorded. The answers given now are different."
            );
            assert!(error.contains("answers given now are different"), "{error}");
            assert!(steps.done().is_empty());
        }
    }

    #[test]
    fn an_adopted_service_is_recorded_with_its_version_unknown() {
        let found = Unrecorded {
            mode: Mode::Service { tailscale: false },
            url: "http://127.0.0.1:7420/mcp".into(),
            key_file: Some("/home/sam/.config/kkt/access-key".into()),
        };
        let answers = Answers {
            adopt: true,
            clients: Some(Vec::new()),
            ..Answers::default()
        };
        let steps = with_found(Ok(found));
        let record = run(&answers, "0.5.1", "/mcp", &Script::default(), &steps).expect("setup");
        assert_eq!(record.written_by, SETUP_UNKNOWN_VERSION);
        assert_eq!(record.mode, Mode::Service { tailscale: false });
        assert_eq!(
            steps.done(),
            [
                "record service http://127.0.0.1:7420/mcp",
                "doctor",
                "forget unfinished"
            ]
        );
    }

    #[test]
    fn a_noted_unfinished_setup_is_continued_not_adopted() {
        let steps = with_left_over(with_found(Ok(found_docker())));
        let ask = Script::with(vec![Reply::Confirm(true)]);
        run(&docker_flags(), "0.5.1", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(*ask.asked.borrow(), ["Continue that setup?"]);
    }

    #[test]
    fn adopt_never_continues_an_install_that_had_not_finished() {
        let answers = Answers {
            adopt: true,
            ..docker_flags()
        };
        for interactive in [false, true] {
            let steps = Fake::default();
            *steps.unfinished.borrow_mut() = Some(Unfinished {
                record: None,
                ..left_over()
            });
            let ask = Script {
                interactive,
                ..Script::default()
            };
            let error = run(&answers, "0.5.1", "/mcp", &ask, &steps)
                .expect_err("not adopted")
                .to_string();
            // Pinned exactly: what a person is told.
            assert_eq!(
                error.to_string(),
                "--adopt installs nothing, but this setup had not finished installing its server; run `kkt setup` without --adopt to continue it"
            );
            assert!(error.contains("--adopt installs nothing"), "{error}");
            assert!(ask.asked.borrow().is_empty());
            assert!(steps.done().is_empty(), "{:?}", steps.done());
        }
    }

    #[test]
    fn adopt_continues_a_finished_install_from_its_check() {
        // --adopt installs nothing, an admin key included, even when asked
        // for one (`the_admin_key_flag_on_a_continued_setup_adds_one_without_installing`
        // covers the same continuation without --adopt).
        for admin_key in [None, Some(true)] {
            let answers = Answers {
                adopt: true,
                admin_key,
                ..docker_flags()
            };
            let steps = with_left_over(Fake::default());
            run(&answers, "0.5.1", "/mcp", &Script::default(), &steps).expect("setup");
            let done = steps.done();
            assert!(
                done.iter()
                    .all(|d| !d.starts_with("install") && !d.starts_with("admin key")),
                "{done:?}"
            );
            assert_eq!(done[0], "doctor", "{done:?}");
        }
    }

    const OTHER: &str = "https://other.example/mcp";

    /// The record of a Docker machine, whose server is at
    /// https://kkt.tail1234.ts.net/mcp.
    fn docker_record() -> Record {
        super::record(super::docker())
    }

    fn on(earlier: Record) -> Fake {
        Fake {
            earlier: Some(Ok(earlier)),
            ..Fake::default()
        }
    }

    fn told(ask: &Script) -> String {
        ask.told.borrow().join("\n")
    }

    #[test]
    fn a_client_setup_on_a_server_machine_switches_only_its_clients() {
        let steps = on(docker_record());
        let ask = Script::default();
        let answers = Answers {
            url: Some(OTHER.into()),
            ..client_flags()
        };
        let record = run(&answers, "0.8.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(
            record,
            Record {
                clients: Some(Server {
                    url: OTHER.into(),
                    key_file: Some("/keys/kkt".into()),
                }),
                ..docker_record()
            }
        );
        assert_eq!(
            steps.done(),
            [
                "doctor",
                "connect codex key=/keys/kkt",
                format!("record docker https://kkt.tail1234.ts.net/mcp clients={OTHER}").as_str(),
            ],
            "nothing installed, and no note of an unfinished setup removed"
        );
        let told = told(&ask);
        assert!(
            told.contains("kkt runs here in Docker, from /home/sam/.local/share/kashkeshet/docker, and stays as it is"),
            "{told}"
        );
        assert!(
            told.contains(&format!("This machine's clients use {OTHER}")),
            "{told}"
        );
    }

    #[test]
    fn a_typed_key_for_a_server_machines_clients_goes_in_their_table() {
        let steps = on(docker_record());
        let ask = Script::with(vec![Reply::Text(KEY)]);
        let answers = Answers {
            url: Some(OTHER.into()),
            key_file: None,
            ..client_flags()
        };
        let record = run(&answers, "0.8.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(record.key_file, docker_record().key_file);
        assert_eq!(
            record.clients.and_then(|c| c.key_file),
            Some("/home/sam/.config/kkt/client-access-key-abc".into())
        );
        assert!(steps.done().contains(&format!("keep key for {OTHER}")));
    }

    #[test]
    fn a_client_setup_naming_the_local_server_points_the_clients_back() {
        let switched = Record {
            clients: Some(Server {
                url: OTHER.into(),
                key_file: None,
            }),
            ..docker_record()
        };
        let steps = on(switched);
        let ask = Script::default();
        let record = run(&client_flags(), "0.8.0", "/mcp", &ask, &steps).expect("setup");
        assert_eq!(record, docker_record());
        assert!(
            steps
                .done()
                .contains(&"connect codex key=/home/sam/.config/kkt/docker-access-key".into()),
            "the local server's own key: {:?}",
            steps.done()
        );
    }

    #[test]
    fn setting_up_the_other_kind_of_server_is_refused_before_anything_changes() {
        let answers = Answers {
            purpose: Some(Purpose::Service),
            ..docker_flags()
        };
        let steps = on(docker_record());
        let error = run(&answers, "0.8.0", "/mcp", &Script::default(), &steps)
            .expect_err("refused")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "kkt runs here in Docker, from /home/sam/.local/share/kashkeshet/docker (see `kkt status`). Setting kkt up as a service instead would leave that server running with nothing to manage it, so nothing was changed. Run `kkt uninstall` first to remove it, or `kkt switch <url>` to point only this machine's clients at another server"
        );
        assert!(error.contains("kkt runs here in Docker"), "{error}");
        assert!(error.contains("kkt uninstall"), "{error}");
        assert!(error.contains("kkt switch"), "{error}");
        assert!(steps.done().is_empty(), "{:?}", steps.done());

        let steps = on(super::record(Mode::Service { tailscale: true }));
        let error = run(&docker_flags(), "0.8.0", "/mcp", &Script::default(), &steps)
            .expect_err("refused")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "kkt runs here as a service (see `kkt status`). Setting kkt up in Docker instead would leave that server running with nothing to manage it, so nothing was changed. Run `kkt uninstall` first to remove it, or `kkt switch <url>` to point only this machine's clients at another server"
        );
        assert!(error.contains("kkt runs here as a service"), "{error}");
        assert!(steps.done().is_empty(), "{:?}", steps.done());

        // Continuing a stopped setup of the other kind is refused too.
        let steps = with_left_over(on(super::record(Mode::Service { tailscale: false })));
        let error = run(&docker_flags(), "0.8.0", "/mcp", &Script::default(), &steps)
            .expect_err("refused")
            .to_string();
        // Pinned exactly: what a person is told.
        assert_eq!(
            error.to_string(),
            "kkt runs here as a service (see `kkt status`). Setting kkt up in Docker instead would leave that server running with nothing to manage it, so nothing was changed. Run `kkt uninstall` first to remove it, or `kkt switch <url>` to point only this machine's clients at another server"
        );
        assert!(error.contains("kkt runs here as a service"), "{error}");
        assert!(steps.done().is_empty(), "{:?}", steps.done());
    }

    #[test]
    fn setting_up_the_same_kind_of_server_again_installs_it_again() {
        let steps = on(docker_record());
        let record =
            run(&docker_flags(), "0.8.0", "/mcp", &Script::default(), &steps).expect("setup");
        assert!(matches!(record.mode, Mode::Docker(_)));
        assert!(steps.done().iter().any(|d| d.starts_with("install docker")));
    }

    #[test]
    fn an_unreadable_record_is_named_and_replaced() {
        let steps = Fake {
            earlier: Some(Err("the setup record /x is not valid".into())),
            ..Fake::default()
        };
        let ask = Script::default();
        run(&client_flags(), "0.8.0", "/mcp", &ask, &steps).expect("setup");
        assert!(
            told(&ask).contains("the setup record /x is not valid; setup replaces it."),
            "{}",
            told(&ask)
        );
        assert!(steps.recorded());
    }

    mod switching {
        use super::*;

        /// Every sentence `kkt switch` refuses with, pinned exactly.
        #[test]
        fn every_switch_refusal_says_what_it_always_said() {
            let said = |how: &Switch, steps: &Fake| {
                switch(how, "0.8.0", "/mcp", &Script::default(), steps)
                    .expect_err("refused")
                    .to_string()
            };
            assert_eq!(
                said(&to(OTHER), &Fake::default()),
                format!(
                    "this machine has no setup record; run `kkt setup --mode client --url '{OTHER}' --clients none --no-allow-kkt`"
                )
            );
            let local = Switch {
                to: Target::Local,
                key_file: None,
                clients: None,
            };
            assert_eq!(
                said(&local, &on(client_record())),
                "--local is for a machine that runs a kkt server, and this one is a client of https://old.example/mcp; give the server's address instead"
            );
            let unreachable = Fake {
                bad_addresses: vec![OTHER],
                ..on(client_record())
            };
            assert_eq!(
                said(&to(OTHER), &unreachable),
                format!(
                    "the server at {OTHER} did not pass its check, so nothing was changed:\nproblem: server: connection refused"
                )
            );
            let failing = Fake {
                connected: vec![Client::ClaudeCode, Client::Codex],
                fail_connect: Some(Client::Codex),
                ..on(client_record())
            };
            assert_eq!(
                said(&to(OTHER), &failing),
                "could not connect Codex, so the record still names https://old.example/mcp; fix that and run `kkt switch` again"
            );
        }

        fn to(url: &str) -> Switch {
            Switch {
                to: Target::Url(url.into()),
                key_file: None,
                clients: None,
            }
        }

        fn client_record() -> Record {
            Record {
                mode: Mode::Client,
                written_by: "0.6.0".into(),
                url: "https://old.example/mcp".into(),
                key_file: Some("/keys/old".into()),
                clients: None,
            }
        }

        #[test]
        fn a_client_machine_switches_its_connected_clients_after_checking() {
            let steps = Fake {
                connected: vec![Client::ClaudeCode, Client::Codex],
                ..on(client_record())
            };
            let ask = Script::default();
            let record = switch(&to(OTHER), "0.8.0", "/mcp", &ask, &steps).expect("switch");
            assert_eq!(
                record,
                Record {
                    written_by: "0.8.0".into(),
                    url: OTHER.into(),
                    ..client_record()
                },
                "with no terminal, the current key"
            );
            assert_eq!(
                steps.checked(),
                [
                    format!("address {OTHER}"),
                    format!("key file /keys/old for {OTHER}")
                ]
            );
            assert_eq!(
                steps.done(),
                [
                    "connect claude-code key=/keys/old",
                    "connect codex key=/keys/old",
                    format!("record client {OTHER}").as_str(),
                ]
            );
            let told = told(&ask);
            assert!(
                told.contains(&format!("clients now use {OTHER}.")),
                "{told}"
            );
            assert!(!told.contains("(before:"), "{told}");
        }

        #[test]
        fn switch_reports_each_clients_own_previous_url_and_omits_unknown() {
            let service = crate::tests::record(Mode::Service { tailscale: false });
            let steps = Fake {
                connected: vec![Client::ClaudeCode, Client::Codex],
                client_urls: vec![(Client::Codex, "https://mfb.example/mcp")],
                ..on(service)
            };
            let ask = Script::default();
            switch(
                &Switch {
                    to: Target::Local,
                    key_file: None,
                    clients: None,
                },
                "1.0.0",
                "/mcp",
                &ask,
                &steps,
            )
            .expect("switch --local");
            let told = told(&ask);
            // Codex gets its real previous URL (not the record's URL).
            assert!(
                told.contains("connected codex (before: https://mfb.example/mcp)"),
                "{told}"
            );
            // Claude Code had no prior URL, so no "(before: ...)" is claimed.
            assert!(!told.contains("connected claude-code (before:"), "{told}");
            // Summary line does not claim the record's URL as "(before: ...)".
            assert!(
                told.contains("This machine's clients now use https://kkt.tail1234.ts.net/mcp."),
                "{told}"
            );
            assert!(
                !told.contains("(before: https://kkt.tail1234.ts.net/mcp)"),
                "{told}"
            );
        }

        #[test]
        fn a_failed_check_changes_nothing() {
            for steps in [
                Fake {
                    bad_addresses: vec![OTHER],
                    connected: vec![Client::Codex],
                    ..on(client_record())
                },
                Fake {
                    bad_keys: vec!["file /keys/old".into()],
                    connected: vec![Client::Codex],
                    ..on(client_record())
                },
            ] {
                let error = switch(&to(OTHER), "0.8.0", "/mcp", &Script::default(), &steps)
                    .expect_err("check")
                    .to_string();
                assert!(error.contains("nothing was changed"), "{error}");
                assert!(steps.done().is_empty(), "{:?}", steps.done());
            }
            let steps = on(client_record());
            let error = switch(
                &to("ftp://kkt.example/mcp"),
                "0.8.0",
                "/mcp",
                &Script::default(),
                &steps,
            )
            .expect_err("url")
            .to_string();
            assert!(error.contains("must be an absolute http://"), "{error}");
            assert!(steps.done().is_empty());
        }

        /// A host and port is completed by setup's rule, says which address
        /// it used, and records that full address, checking the address
        /// only once (N5).
        #[test]
        fn a_host_and_port_is_completed_as_setup_completes_it() {
            let steps = Fake {
                connected: vec![Client::Codex],
                ..on(client_record())
            };
            let ask = Script::default();
            let record =
                switch(&to(" other.example "), "0.8.0", "/mcp", &ask, &steps).expect("switch");
            assert_eq!(record.url, OTHER);
            assert!(
                told(&ask).starts_with(&format!("Using {OTHER}")),
                "{}",
                told(&ask)
            );
            assert_eq!(
                steps.checked(),
                [
                    format!("address {OTHER}"),
                    format!("key file /keys/old for {OTHER}"),
                ]
            );

            // On this machine, with no https there, http, as setup does.
            let https = "https://127.0.0.1:7420/kkt";
            let steps = Fake {
                no_https: vec![https],
                ..on(client_record())
            };
            let record = switch(
                &to("127.0.0.1:7420"),
                "0.8.0",
                "/kkt",
                &Script::default(),
                &steps,
            )
            .expect("switch");
            assert_eq!(record.url, "http://127.0.0.1:7420/kkt");

            // On another machine with no https: only https, and the hint.
            let steps = Fake {
                no_https: vec!["https://192.168.1.5:7420/mcp"],
                ..on(client_record())
            };
            let error = switch(
                &to("192.168.1.5:7420"),
                "0.8.0",
                "/mcp",
                &Script::default(),
                &steps,
            )
            .expect_err("no https")
            .to_string();
            assert!(
                error.starts_with(
                    "the server at 192.168.1.5:7420 did not pass its check, so nothing was changed:\n"
                ),
                "{error}"
            );
            assert!(
                error.ends_with("give its full address, such as http://192.168.1.5:7420/mcp"),
                "{error}"
            );
            assert!(steps.done().is_empty());
        }

        /// A host and port holding a secret is refused by the address rule,
        /// with or without a record, and never repeated (N5).
        #[test]
        fn a_host_and_port_with_a_secret_is_refused_without_repeating_it() {
            for given in ["kkt:hunter2@kkt.example", "kkt.example/mcp?token=hunter2"] {
                for steps in [on(client_record()), Fake::default()] {
                    let error = switch(&to(given), "0.8.0", "/mcp", &Script::default(), &steps)
                        .expect_err("refused")
                        .to_string();
                    assert!(!error.contains("hunter2"), "{error}");
                    assert!(error.contains("put credentials in the key file"), "{error}");
                    assert!(steps.checked().is_empty(), "{given}");
                    assert!(steps.done().is_empty(), "{given}");
                }
            }
        }

        /// A full address the address rule refuses is never repeated,
        /// with or without a record, and nothing is asked or changed.
        #[test]
        fn a_refused_full_address_is_never_repeated() {
            for given in [
                "https://kkt:hunter2@kkt.example/mcp",
                "https://kkt.example/mcp?token=hunter2",
                "https://kkt.example/mcp#hunter2",
            ] {
                for steps in [on(client_record()), on(docker_record()), Fake::default()] {
                    let ask = Script::default();
                    let error = switch(&to(given), "0.8.0", "/mcp", &ask, &steps)
                        .expect_err("refused")
                        .to_string();
                    assert!(!error.contains("hunter2"), "{error}");
                    assert!(error.contains("put credentials in the key file"), "{error}");
                    assert!(!told(&ask).contains("hunter2"), "{}", told(&ask));
                    assert!(ask.asked.borrow().is_empty(), "{given}");
                    assert!(steps.checked().is_empty(), "{given}");
                    assert!(steps.done().is_empty(), "{given}");
                }
            }
        }

        /// With no record, a host and port is passed on to setup as given.
        #[test]
        fn with_no_record_a_host_and_port_is_passed_on_to_setup() {
            let error = switch(
                &to("kkt.example:8443"),
                "0.8.0",
                "/mcp",
                &Script::default(),
                &Fake::default(),
            )
            .expect_err("no record")
            .to_string();
            assert_eq!(
                error,
                "this machine has no setup record; run `kkt setup --mode client --url 'kkt.example:8443' --clients none --no-allow-kkt`"
            );
        }

        /// A host and port that stands for this machine's own server sends
        /// the clients back to it, as its full address does.
        #[test]
        fn a_host_and_port_of_the_server_here_goes_back_to_it() {
            let https = "https://kkt.tail1234.ts.net/mcp";
            let steps = on(docker_record());
            let ask = Script::default();
            let record =
                switch(&to("kkt.tail1234.ts.net"), "0.8.0", "/mcp", &ask, &steps).expect("switch");
            assert_eq!(record.for_clients().url, https);
            assert!(
                told(&ask).contains("That is the server on this machine"),
                "{}",
                told(&ask)
            );
        }

        #[test]
        fn a_server_machine_keeps_its_server_and_records_the_clients_server() {
            let steps = Fake {
                connected: vec![Client::Codex],
                ..on(docker_record())
            };
            let ask = Script::default();
            let how = Switch {
                key_file: Some("/keys/other".into()),
                ..to(OTHER)
            };
            let record = switch(&how, "0.8.0", "/mcp", &ask, &steps).expect("switch");
            assert_eq!(
                record,
                Record {
                    clients: Some(Server {
                        url: OTHER.into(),
                        key_file: Some("/keys/other".into()),
                    }),
                    ..docker_record()
                }
            );
            assert_eq!(
                steps.done(),
                [
                    "connect codex key=/keys/other",
                    format!("record docker https://kkt.tail1234.ts.net/mcp clients={OTHER}")
                        .as_str(),
                ]
            );
            assert!(told(&ask).contains("and stays as it is"), "{}", told(&ask));

            // --local points them back, with the local server's key.
            let steps = Fake {
                connected: vec![Client::Codex],
                ..on(record)
            };
            let how = Switch {
                to: Target::Local,
                key_file: None,
                clients: None,
            };
            let back = switch(&how, "0.8.0", "/mcp", &Script::default(), &steps).expect("local");
            assert_eq!(back, docker_record());
            assert_eq!(
                steps.done(),
                [
                    "connect codex key=/home/sam/.config/kkt/docker-access-key",
                    "record docker https://kkt.tail1234.ts.net/mcp",
                ]
            );
        }

        #[test]
        fn local_is_refused_on_a_client_machine() {
            let steps = on(client_record());
            let how = Switch {
                to: Target::Local,
                key_file: None,
                clients: None,
            };
            let error = switch(&how, "0.8.0", "/mcp", &Script::default(), &steps)
                .expect_err("client")
                .to_string();
            assert!(
                error.contains("--local is for a machine that runs"),
                "{error}"
            );
            assert!(steps.done().is_empty() && steps.checked().is_empty());
        }

        #[test]
        fn setup_advice_selects_clients_with_existing_entries() {
            let steps = Fake {
                connected: vec![Client::OpenCode, Client::Agy],
                ..Fake::default()
            };
            let error = switch(&to(OTHER), "0.8.0", "/mcp", &Script::default(), &steps)
                .expect_err("none")
                .to_string();
            assert_eq!(
                error,
                format!(
                    "this machine has no setup record; run `kkt setup --mode client --url '{OTHER}' --clients opencode,agy --no-allow-kkt`"
                )
            );
            assert!(steps.done().is_empty());
        }

        #[test]
        fn at_a_terminal_the_key_file_is_asked_offering_the_current_one() {
            // Enter keeps the current key file.
            let steps = on(client_record());
            let ask = Script::with(vec![Reply::Enter]);
            let record = switch(&to(OTHER), "0.8.0", "/mcp", &ask, &steps).expect("switch");
            assert_eq!(record.key_file, Some("/keys/old".into()));
            assert_eq!(*ask.asked.borrow(), ["--key-file"]);
            // `none` means the server has no key; a relative path is asked
            // for again.
            let steps = on(client_record());
            let ask = Script::with(vec![Reply::Text("keys/new"), Reply::Text("none")]);
            let record = switch(&to(OTHER), "0.8.0", "/mcp", &ask, &steps).expect("switch");
            assert_eq!(record.key_file, None);
            assert!(told(&ask).contains("keys/new is not an absolute path"));
            assert_eq!(steps.checked()[1], format!("key none for {OTHER}"));
            // --key-file is not asked about.
            let steps = on(client_record());
            let ask = Script::with(vec![]);
            let how = Switch {
                key_file: Some("/keys/given".into()),
                ..to(OTHER)
            };
            let record = switch(&how, "0.8.0", "/mcp", &ask, &steps).expect("switch");
            assert_eq!(record.key_file, Some("/keys/given".into()));
            assert!(ask.asked.borrow().is_empty());
        }

        #[test]
        fn clients_given_replace_those_connected_and_none_is_said() {
            let steps = Fake {
                connected: vec![Client::Codex],
                ..on(client_record())
            };
            let how = Switch {
                clients: Some(vec![Client::OpenCode]),
                ..to(OTHER)
            };
            switch(&how, "0.8.0", "/mcp", &Script::default(), &steps).expect("switch");
            assert_eq!(steps.done()[0], "connect opencode key=/keys/old");

            let steps = on(client_record());
            let ask = Script::default();
            switch(&to(OTHER), "0.8.0", "/mcp", &ask, &steps).expect("switch");
            assert!(
                told(&ask).contains("No client here has kkt set up"),
                "{}",
                told(&ask)
            );
            assert!(steps.recorded());
        }

        #[test]
        fn a_client_that_cannot_be_connected_leaves_the_record() {
            let steps = Fake {
                connected: vec![Client::Codex],
                fail_connect: Some(Client::Codex),
                ..on(client_record())
            };
            let error = switch(&to(OTHER), "0.8.0", "/mcp", &Script::default(), &steps)
                .expect_err("fail")
                .to_string();
            assert!(error.contains("could not connect Codex"), "{error}");
            assert!(
                error.contains("still names https://old.example/mcp"),
                "{error}"
            );
            assert!(!steps.recorded());
        }

        #[test]
        fn switch_closing_line_names_only_the_clients_that_moved() {
            // Partial subset (2 of 3 connected): names only Codex and OpenCode.
            let steps = Fake {
                connected: vec![Client::ClaudeCode, Client::Codex, Client::OpenCode],
                ..on(client_record())
            };
            let ask = Script::default();
            let how = Switch {
                clients: Some(vec![Client::Codex, Client::OpenCode]),
                ..to(OTHER)
            };
            switch(&how, "0.8.0", "/mcp", &ask, &steps).expect("switch");
            let told = ask.told.borrow().join("\n");
            assert!(
                told.contains(&format!(
                    "Codex and OpenCode now use {OTHER}. `kkt watch`, `kkt register`, \
                     `kkt reclaim` and `kkt doctor` use it too."
                )),
                "{told}"
            );
            assert!(!told.contains("This machine's clients now use"), "{told}");

            // Single client moved (1 of 2 connected): singular verb "uses".
            let steps = Fake {
                connected: vec![Client::ClaudeCode, Client::Codex],
                ..on(client_record())
            };
            let ask = Script::default();
            let how = Switch {
                clients: Some(vec![Client::Codex]),
                ..to(OTHER)
            };
            switch(&how, "0.8.0", "/mcp", &ask, &steps).expect("switch");
            let told = ask.told.borrow().join("\n");
            assert!(told.contains(&format!("Codex now uses {OTHER}.")), "{told}");
            assert!(!told.contains("This machine's clients now use"), "{told}");

            // All connected clients moved: keeps "This machine's clients now use".
            let steps = Fake {
                connected: vec![Client::Codex, Client::OpenCode],
                ..on(client_record())
            };
            let ask = Script::default();
            let how = Switch {
                clients: Some(vec![Client::Codex, Client::OpenCode]),
                ..to(OTHER)
            };
            switch(&how, "0.8.0", "/mcp", &ask, &steps).expect("switch");
            let told = ask.told.borrow().join("\n");
            assert!(
                told.contains(&format!("This machine's clients now use {OTHER}.")),
                "{told}"
            );

            // Explicit --clients none: says no client configs were changed.
            let steps = Fake {
                connected: vec![Client::ClaudeCode],
                ..on(client_record())
            };
            let ask = Script::default();
            let how = Switch {
                clients: Some(vec![]),
                ..to(OTHER)
            };
            switch(&how, "0.8.0", "/mcp", &ask, &steps).expect("switch");
            let told = ask.told.borrow().join("\n");
            assert!(
                told.contains(&format!(
                    "No client configs were changed. `kkt watch`, `kkt register`, \
                     `kkt reclaim` and `kkt doctor` now use {OTHER}."
                )),
                "{told}"
            );

            // Zero connected clients (no --clients flag): must not say "This machine's clients now use".
            let steps = Fake {
                connected: Vec::new(),
                ..on(client_record())
            };
            let ask = Script::default();
            switch(&to(OTHER), "0.8.0", "/mcp", &ask, &steps).expect("switch");
            let told = ask.told.borrow().join("\n");
            assert!(told.contains("No client here has kkt set up"), "{told}");
            assert!(
                told.contains(&format!(
                    "`kkt watch`, `kkt register`, `kkt reclaim` and `kkt doctor` now use {OTHER}."
                )),
                "{told}"
            );
            assert!(!told.contains("This machine's clients now use"), "{told}");

            // Repeated client in --clients is deduplicated.
            let steps = Fake {
                connected: vec![Client::Codex, Client::OpenCode],
                ..on(client_record())
            };
            let ask = Script::default();
            let how = Switch {
                clients: Some(vec![Client::Codex, Client::Codex]),
                ..to(OTHER)
            };
            switch(&how, "0.8.0", "/mcp", &ask, &steps).expect("switch");
            let told = ask.told.borrow().join("\n");
            assert!(told.contains(&format!("Codex now uses {OTHER}.")), "{told}");
            assert!(!told.contains("Codex and Codex"), "{told}");
        }
    }
}

/// What `kkt status` says of an unfinished setup and of an unrecorded
/// install comes from these summaries.
#[test]
fn the_unfinished_and_unrecorded_summaries_are_pinned() {
    let noted = |purpose: Purpose, record: Option<Record>| Unfinished {
        purpose,
        tailscale: false,
        allow_hosts: Vec::new(),
        clients: Vec::new(),
        tailscale_login: None,
        record,
    };
    assert_eq!(
        noted(Purpose::Service, None).summary(),
        "An earlier `kkt setup` began to install a server here as a service, but stopped \
         before the install finished; parts of it may be running."
    );
    assert_eq!(
        noted(Purpose::Docker, None).summary(),
        "An earlier `kkt setup` began to install a server here in Docker, but stopped \
         before the install finished; parts of it may be running."
    );
    assert_eq!(
        noted(Purpose::Docker, Some(record(docker()))).summary(),
        "An earlier `kkt setup` installed a server here in Docker, from \
         /home/sam/.local/share/kashkeshet/docker, for clients at \
         https://kkt.tail1234.ts.net/mcp, but stopped before recording it."
    );
    let found = |mode: Mode| Unrecorded {
        mode,
        url: "http://127.0.0.1:9000/mcp".into(),
        key_file: None,
    };
    assert_eq!(
        found(Mode::Service { tailscale: false }).summary(),
        "Found a kkt server as a service, for clients at http://127.0.0.1:9000/mcp, not \
         recorded."
    );
    assert_eq!(
        found(docker()).summary(),
        "Found a kkt server in Docker from /home/sam/.local/share/kashkeshet/docker, for \
         clients at http://127.0.0.1:9000/mcp, not recorded."
    );
}
