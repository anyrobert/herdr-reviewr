//! herdr-core (`hc`) integration: reviewr as a plain program in a terminal of the Herdr app.

use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::herdr::{AgentChoice, HerdrError, SendError, SendTarget, pasted, var};
use crate::logln;
use crate::turn::Status;

/// The terminal the launcher says the review is for.
const AGENT_VAR: &str = "REVIEWR_HC_AGENT";

/// How long one hc call may run.
const CALL_BOUND: Duration = Duration::from_secs(8);

/// Ctrl+backslash, which detaches `hc attach` and leaves the terminal running.
const DETACH: &str = "\x1c";

/// The largest review one paste carries.
const MAX_TEXT_BYTES: usize = 256 * 1024;

/// A plain program in an hc terminal: no herdr plugin environment, an `HC_TERMINAL_ID`.
pub fn active() -> bool {
    mode(|name| var(name).is_some())
}

fn mode(has: impl Fn(&str) -> bool) -> bool {
    has("HC_TERMINAL_ID")
        && !["HERDR_ENV", "HERDR_PANE_ID", "HERDR_SOCKET_PATH", "HERDR_PLUGIN_ID"]
            .iter()
            .any(|name| has(name))
}

#[derive(Debug, Deserialize)]
struct Listing {
    terminals: Vec<Terminal>,
}

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
struct Terminal {
    address: String,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    r#where: Option<String>,
}

impl Terminal {
    fn is_agent(&self) -> bool {
        self.status.is_some()
    }

    fn choice(&self) -> AgentChoice {
        AgentChoice {
            pane_id: self.address.clone(),
            name: self
                .agent
                .clone()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| self.address.clone()),
            state: self.status.clone().unwrap_or_default(),
            tab: self.r#where.clone().unwrap_or_default(),
        }
    }
}

fn parse_terminals(json: &str) -> Result<Vec<Terminal>, HerdrError> {
    serde_json::from_str::<Listing>(json)
        .map(|listing| listing.terminals)
        .map_err(|_| HerdrError::Unreadable)
}

/// One of the app's tools: on the inherited PATH, then `~/.local/bin`, else the host bins.
fn tool(name: &str) -> std::process::Command {
    crate::proc::user_command(name)
        .or_else(|| {
            let local = dirs::home_dir()?.join(".local/bin").join(name);
            local.is_file().then(|| std::process::Command::new(local))
        })
        .unwrap_or_else(|| crate::proc::command(name))
}

fn call(args: &[&str]) -> Result<String, HerdrError> {
    let mut cmd = tool("hc");
    cmd.args(args);
    let deadline = Instant::now() + CALL_BOUND;
    match crate::proc::run_tree(cmd, || Instant::now() >= deadline) {
        Ok(stdout) => Ok(stdout),
        Err(error) => {
            logln!("hc {args:?} failed: {error:?}");
            Err(HerdrError::Unanswered)
        }
    }
}

fn terminals() -> Result<Vec<Terminal>, HerdrError> {
    parse_terminals(&call(&["ls", "--json"])?)
}

/// The preferred agent alone, else the lone agent, else the picker over all but our own terminal.
pub fn send_target(choose: bool) -> Result<SendTarget, SendError> {
    let me = var("HC_TERMINAL_ID");
    let preferred = var(AGENT_VAR);
    target_among(terminals()?, me.as_deref(), preferred.as_deref(), choose)
}

fn target_among(
    terminals: Vec<Terminal>,
    me: Option<&str>,
    preferred: Option<&str>,
    choose: bool,
) -> Result<SendTarget, SendError> {
    let others: Vec<Terminal> =
        terminals.into_iter().filter(|t| Some(t.address.as_str()) != me).collect();
    let named = preferred.and_then(|want| others.iter().position(|t| t.address == want));
    let mut agents: Vec<Terminal> = Vec::new();
    for (index, terminal) in others.into_iter().enumerate() {
        if Some(index) == named {
            agents.insert(0, terminal);
        } else if terminal.is_agent() {
            agents.push(terminal);
        }
    }
    if named.is_some() && !choose {
        agents.truncate(1);
    } else if preferred.is_some() && named.is_none() && !choose {
        return Err(SendError::NoAgent);
    }
    match agents.as_slice() {
        [] => Err(SendError::NoAgent),
        [only] if !choose => Ok(SendTarget::One(only.choice())),
        _ => Ok(SendTarget::Many(agents.iter().map(Terminal::choice).collect())),
    }
}

fn readiness_in(terminals: &[Terminal], address: &str) -> Result<(), SendError> {
    match terminals.iter().find(|t| t.address == address) {
        None => Err(HerdrError::PaneGone.into()),
        Some(t) if t.status.as_deref().map(Status::from_wire) == Some(Status::Blocked) => {
            Err(SendError::AtPrompt)
        }
        Some(_) => Ok(()),
    }
}

/// Type `text` into the agent's input unsubmitted: hc sends always press Enter, so a pty client
/// of `hc attach` pastes it and detaches.
pub fn send_text(address: &str, text: &str) -> Result<(), SendError> {
    let paste = pasted(text);
    if paste.len() > MAX_TEXT_BYTES {
        return Err(SendError::TooLarge);
    }
    readiness_in(&terminals()?, address)?;
    Ok(attach_paste(address, &paste)?)
}

#[cfg(unix)]
fn attach_paste(address: &str, paste: &str) -> Result<(), HerdrError> {
    let hc = tool("hc").get_program().to_string_lossy().into_owned();
    let mut cmd = crate::proc::command("script");
    if cfg!(target_os = "macos") {
        cmd.args(["-q", "/dev/null", &hc, "attach", address]);
    } else {
        cmd.args(["-q", "-c", &format!("'{hc}' attach {address}"), "/dev/null"]);
    }
    let mut child =
        cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(
            |error| {
                logln!("script for hc attach could not run: {error}");
                HerdrError::Unanswered
            },
        )?;
    let mut stdin = child.stdin.take().ok_or(HerdrError::Unanswered)?;
    let paste = paste.to_owned();
    let feeder = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let pasted = stdin.write_all(paste.as_bytes()).and_then(|()| stdin.flush());
        std::thread::sleep(Duration::from_millis(300));
        pasted.and_then(|()| stdin.write_all(DETACH.as_bytes())).and_then(|()| stdin.flush())
    });
    let deadline = Instant::now() + CALL_BOUND;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                logln!("hc attach unanswered after {CALL_BOUND:?}");
                return Err(HerdrError::Unanswered);
            }
        }
    }
    match feeder.join() {
        Ok(Ok(())) => Ok(()),
        _ => Err(HerdrError::Unanswered),
    }
}

#[cfg(not(unix))]
fn attach_paste(_address: &str, _paste: &str) -> Result<(), HerdrError> {
    Err(HerdrError::Unanswered)
}

/// Bring the agent's terminal forward in the app; best effort.
pub fn focus(address: &str) -> Result<(), HerdrError> {
    let params = serde_json::json!({ "terminal": address }).to_string();
    let mut cmd = tool("herdr-app");
    cmd.args(["do", "agent.focus", &params]);
    let deadline = Instant::now() + CALL_BOUND;
    crate::proc::run_tree(cmd, || Instant::now() >= deadline)
        .map(drop)
        .map_err(|_| HerdrError::Unanswered)
}

/// The config directory of the herdr plugin when it exists, so the app run reads the same settings.
pub fn config_dir() -> Option<PathBuf> {
    let dir = dirs::home_dir()?.join(".config/herdr/plugins/config").join(crate::herdr::PLUGIN_ID);
    dir.is_dir().then_some(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LS: &str = r#"{"terminals":[
        {"address":"t1","agent":"claude-code","cwd":"/a","state":"live","status":"idle","turn":3,"where":"api / main"},
        {"address":"t2","agent":"zsh","cwd":"/a","state":"live","status":null,"turn":0,"where":"api / shell"},
        {"address":"t3","agent":"codex","cwd":"/b","state":"live","status":"blocked","turn":1,"where":"web / main"},
        {"address":"t4","agent":"claude-code","cwd":"/c","state":"live","status":"working","turn":1}
    ]}"#;

    fn parsed() -> Vec<Terminal> {
        parse_terminals(LS).unwrap()
    }

    fn addresses(target: SendTarget) -> Vec<String> {
        match target {
            SendTarget::One(row) => vec![row.pane_id],
            SendTarget::Many(rows) => rows.into_iter().map(|row| row.pane_id).collect(),
        }
    }

    #[test]
    fn app_mode_needs_an_hc_terminal_and_no_herdr_environment() {
        let env = |set: &'static [&'static str]| move |name: &str| set.contains(&name);
        assert!(mode(env(&["HC_TERMINAL_ID"])));
        assert!(!mode(env(&[])));
        assert!(!mode(env(&["HC_TERMINAL_ID", "HERDR_PANE_ID"])));
        assert!(!mode(env(&["HC_TERMINAL_ID", "HERDR_SOCKET_PATH"])));
        assert!(!mode(env(&["HC_TERMINAL_ID", "HERDR_PLUGIN_ID"])));
    }

    #[test]
    fn only_terminals_with_a_status_are_agents() {
        let agents: Vec<_> = parsed().into_iter().filter(Terminal::is_agent).collect();
        let found: Vec<_> = agents.iter().map(|t| t.address.as_str()).collect();
        assert_eq!(found, ["t1", "t3", "t4"]);
    }

    #[test]
    fn rows_carry_the_agent_state_and_where() {
        let row = parsed()[0].choice();
        assert_eq!(row.name, "claude-code");
        assert_eq!(row.state, "idle");
        assert_eq!(row.tab, "api / main");
        assert_eq!(parsed()[3].choice().tab, "");
    }

    #[test]
    fn a_listing_that_is_not_json_is_unreadable() {
        assert_eq!(parse_terminals("nope").unwrap_err(), HerdrError::Unreadable);
    }

    #[test]
    fn the_preferred_agent_is_the_only_target() {
        let target = target_among(parsed(), Some("t9"), Some("t3"), false).unwrap();
        assert_eq!(target, SendTarget::One(parsed()[2].choice()));
    }

    #[test]
    fn a_named_terminal_is_a_target_even_without_an_agent_status() {
        let target = target_among(parsed(), None, Some("t2"), false).unwrap();
        assert_eq!(addresses(target), ["t2"]);
        let target = target_among(parsed(), None, Some("t2"), true).unwrap();
        assert_eq!(addresses(target), ["t2", "t1", "t3", "t4"]);
    }

    #[test]
    fn a_missing_preferred_agent_is_no_agent() {
        let result = target_among(parsed(), None, Some("t8"), false);
        assert_eq!(result, Err(SendError::NoAgent));
    }

    #[test]
    fn choosing_lists_all_agents_with_the_preferred_first() {
        let target = target_among(parsed(), None, Some("t4"), true).unwrap();
        assert_eq!(addresses(target), ["t4", "t1", "t3"]);
    }

    #[test]
    fn without_a_preference_a_lone_agent_sends_and_several_pick() {
        let target = target_among(parsed(), None, None, false).unwrap();
        assert_eq!(addresses(target), ["t1", "t3", "t4"]);
        let lone = target_among(parsed(), Some("t1"), None, false).unwrap();
        assert_eq!(addresses(lone), ["t3", "t4"]);
        let only: Vec<_> = parsed().into_iter().filter(|t| t.address == "t1").collect();
        assert_eq!(addresses(target_among(only, None, None, false).unwrap()), ["t1"]);
    }

    #[test]
    fn our_own_terminal_is_never_a_target() {
        let result = target_among(parsed(), Some("t1"), Some("t1"), false);
        assert_eq!(result, Err(SendError::NoAgent));
    }

    #[test]
    fn no_agents_is_no_agent() {
        let shells: Vec<_> = parsed().into_iter().filter(|t| !t.is_agent()).collect();
        assert_eq!(target_among(shells, None, None, true), Err(SendError::NoAgent));
    }

    #[test]
    fn a_blocked_agent_refuses_and_a_gone_one_is_gone() {
        let all = parsed();
        assert_eq!(readiness_in(&all, "t1"), Ok(()));
        assert_eq!(readiness_in(&all, "t3"), Err(SendError::AtPrompt));
        assert_eq!(readiness_in(&all, "t2"), Ok(()));
        assert_eq!(readiness_in(&all, "t7"), Err(HerdrError::PaneGone.into()));
    }
}
