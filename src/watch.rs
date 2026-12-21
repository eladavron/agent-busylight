//! Follows Copilot's session logs (`session-state/<id>/events.jsonl`) and records
//! each chat's state, for chats whose hooks don't run: VS Code turns hook files
//! off when an organization disables Copilot preview features. Copilot writes
//! these logs either way. A chat whose hook does run is left to the hook.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::harness::Harness;
use crate::hook::{self, Action};
use crate::light::Shared;
use crate::sessions::{self, IDLE_STALE, Light};
use crate::{copilot, settings, wsl};

/// `\\wsl.localhost` is slow, so WSL logs are checked less often.
const WSL_POLL: Duration = Duration::from_secs(5);
/// How often `run` checks whether to stop or to scan again.
const TICK: Duration = Duration::from_millis(25);
/// A newly found log is read from this far before its end, and so is a log
/// that grew by more than `MAX_READ` since the last check.
const TAIL: u64 = 64 * 1024;
const MAX_READ: u64 = 1024 * 1024;
const EVENTS_FILE: &str = "events.jsonl";
/// A log older than this when read gets a backdated state file.
const BACKDATE_AFTER: Duration = Duration::from_secs(10);
const LOG_LIMIT: u64 = 256 * 1024;

struct Chat {
    /// Read up to here.
    offset: u64,
    /// The log's size and time at the last check.
    seen: (u64, Option<SystemTime>),
    /// No activity for `IDLE_STALE`.
    quiet: bool,
    /// The time of a hook-written state file found when following started,
    /// left from an earlier chat run; only a change to it means the hook runs.
    found: Option<SystemTime>,
    /// Its hook reports it, so its log isn't read any more.
    hooked: bool,
}

impl Chat {
    fn new(state_file: &Path) -> Chat {
        Chat {
            offset: 0,
            seen: (0, None),
            quiet: false,
            found: hook_written(state_file),
            hooked: false,
        }
    }
}

/// Where and how chat states are written.
struct Output {
    dir: PathBuf,
    prefix: String,
    /// A paused RDP server reports nothing but chats ending.
    paused: bool,
}

type Chats = HashMap<String, Chat>;

/// Runs until `shared.stop` is set.
pub fn run(shared: &Shared) {
    let local_root = copilot::config_dir().join("session-state");
    let prefix = settings::file_prefix(shared.remote);
    log(&format!(
        "started: reading {}, writing to {}",
        local_root.display(),
        shared.sessions_dir().display()
    ));
    let mut local = Chats::new();
    // Distro -> its session-state folders and their chats.
    let mut wsl_roots: HashMap<String, Vec<(PathBuf, Chats)>> = HashMap::new();
    let mut next_wsl = Instant::now();
    while !shared.stop.load(Relaxed) {
        let now = Instant::now();
        if Harness::Copilot.is_installed() {
            let output = Output {
                dir: shared.sessions_dir(),
                prefix: prefix.clone(),
                paused: shared.remote && shared.paused.load(Relaxed),
            };
            scan(&local_root, &mut local, &output);
            if now >= next_wsl {
                next_wsl = now + WSL_POLL;
                // Reading the folders of a stopped distro would start it.
                let running = wsl::running_distros();
                wsl_roots.retain(|distro, _| running.contains(distro));
                for distro in running {
                    let roots = wsl_roots.entry(distro).or_insert_with_key(|distro| {
                        wsl_session_dirs(distro)
                            .into_iter()
                            .map(|dir| (dir, Chats::new()))
                            .collect()
                    });
                    for (dir, chats) in roots {
                        scan(dir, chats, &output);
                    }
                }
            }
        } else {
            local.clear();
            wsl_roots.clear();
        }
        // Read each time, so a change in the tray menu applies at once.
        let wake = now + shared.poll();
        while !shared.stop.load(Relaxed) && Instant::now() < wake {
            sleep(TICK);
        }
    }
}

/// `~/.copilot/session-state` of each user in the distro that has one.
fn wsl_session_dirs(distro: &str) -> Vec<PathBuf> {
    let root = PathBuf::from(format!(r"\\wsl.localhost\{distro}"));
    let mut homes = vec![root.join("root")];
    if let Ok(entries) = fs::read_dir(root.join("home")) {
        homes.extend(entries.flatten().map(|entry| entry.path()));
    }
    homes
        .into_iter()
        .map(|home| home.join(".copilot").join("session-state"))
        .filter(|dir| dir.is_dir())
        .collect()
}

/// Checks every chat folder in `dir` and records what changed. Only the logs'
/// sizes and times are read, unless a log changed.
fn scan(dir: &Path, chats: &mut Chats, output: &Output) {
    let Ok(entries) = fs::read_dir(dir) else {
        chats.clear();
        return;
    };
    let mut present = HashSet::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        let chat = chats
            .entry(id.clone())
            .or_insert_with(|| Chat::new(&state_path(&id, output)));
        present.insert(id.clone());
        let log = entry.path().join(EVENTS_FILE);
        let Ok(meta) = fs::metadata(&log) else {
            continue;
        };
        let seen = (meta.len(), meta.modified().ok());
        if seen == chat.seen {
            continue;
        }
        let first = chat.seen.1.is_none();
        chat.seen = seen;
        follow(&id, &log, chat, first, output);
    }
    chats.retain(|id, chat| {
        let keep = present.contains(id);
        if !keep && !chat.hooked {
            forget(id, output);
        }
        keep
    });
}

/// Clears the state of a chat whose folder was deleted. Copilot deletes the
/// short-lived sessions it runs for itself (such as naming a chat), often before
/// their log says they ended, which would leave them busy until the timeout.
fn forget(id: &str, output: &Output) {
    let path = state_path(id, output);
    let by_watcher = fs::read_to_string(&path).is_ok_and(|text| text.ends_with('\n') && Light::parse(&text).is_some());
    if by_watcher && fs::remove_file(&path).is_ok() {
        log(&format!("chat {id}: its folder was deleted, so it was cleared"));
    }
}

/// Reads what was added to the log and records the chat's latest state.
fn follow(id: &str, log: &Path, chat: &mut Chat, first: bool, output: &Output) {
    let (len, modified) = chat.seen;
    let age = modified
        .and_then(|time| SystemTime::now().duration_since(time).ok())
        .unwrap_or_default();
    chat.quiet = age > IDLE_STALE;
    if len < chat.offset {
        // Replaced by a new file.
        chat.offset = 0;
    }
    if chat.hooked || (first && chat.quiet) {
        chat.offset = len;
        return;
    }
    let start = if first || len - chat.offset > MAX_READ {
        len.saturating_sub(TAIL)
    } else {
        chat.offset
    };
    let Some(bytes) = read_range(log, start, len) else {
        return;
    };
    // Starting mid-file, the first line is incomplete.
    let skip = if start == chat.offset {
        0
    } else {
        bytes.iter().position(|&b| b == b'\n').map_or(bytes.len(), |at| at + 1)
    };
    let Some(end) = bytes.iter().rposition(|&b| b == b'\n').map(|at| at + 1) else {
        return;
    };
    chat.offset = start + end as u64;
    // Only the latest event that matters counts.
    let action = bytes
        .get(skip..end)
        .unwrap_or_default()
        .rsplit(|&b| b == b'\n')
        .find_map(action_for);
    if let Some(action) = action {
        apply(id, action, chat, age, output);
    }
}

fn read_range(path: &Path, start: u64, end: u64) -> Option<Vec<u8>> {
    // std opens with read, write and delete sharing, so Copilot can keep appending.
    let mut file = File::open(path).ok()?;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(end - start).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// What one log line means for the light. The hook events Copilot logs carry
/// the same input a hook gets, so they're classified like the hook does it.
fn action_for(line: &[u8]) -> Option<Action> {
    let kind = line.strip_prefix(br#"{"type":""#)?;
    let kind = &kind[..kind.iter().position(|&b| b == b'"')?];
    match kind {
        b"user.message" => Some(Action::Set(Light::Busy)),
        // Esc: Copilot logs no agentStop for an interrupted turn.
        b"abort" => Some(Action::Set(Light::Idle)),
        b"session.shutdown" => Some(Action::End),
        b"hook.start" => {
            let value: Value = serde_json::from_slice(line).ok()?;
            let data = value.get("data")?;
            let event = copilot::hook_event(data.get("hookType")?.as_str()?)?;
            hook::classify(event, data.get("input").unwrap_or(&Value::Null))
        }
        _ => None,
    }
}

fn state_path(id: &str, output: &Output) -> PathBuf {
    output.dir.join(format!("{}{}", output.prefix, hook::file_name(id)))
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

/// The hook writes just the state; the watcher ends it with a newline, which
/// readers ignore. So the content shows who wrote the file. File times can't:
/// over RDP drive sharing they aren't reliable right after a write.
fn hook_written(path: &Path) -> Option<SystemTime> {
    let text = fs::read_to_string(path).ok()?;
    (!text.ends_with('\n') && Light::parse(&text).is_some()).then(|| modified(path))?
}

/// `age`: how long ago the log last changed.
fn apply(id: &str, action: Action, chat: &mut Chat, age: Duration, output: &Output) {
    let path = state_path(id, output);
    let by_hook = hook_written(&path);
    if by_hook.is_some() && by_hook != chat.found {
        chat.hooked = true;
        log(&format!("chat {id}: its hook reports it, so its log is no longer read"));
        return;
    }
    match action {
        Action::End => {
            let _ = fs::remove_file(&path);
            chat.found = None;
        }
        Action::Set(_) if output.paused => {}
        Action::Set(state) => {
            if let Err(error) = write(&path, state, age) {
                log(&format!("chat {id}: could not write {}: {error}", path.display()));
            }
        }
    }
}

/// Writes the state. A log that was already quiet when first read is backdated
/// by its age, so the stale rules count from the chat's last activity. Otherwise
/// the file keeps the time its folder gives it, which on an RDP server is the
/// PC's clock, so finish blinks still work there.
fn write(path: &Path, state: Light, age: Duration) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let text = format!("{}\n", state.as_str());
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let replaced = fs::write(&tmp, &text).and_then(|()| hook::replace(&tmp, path));
    if replaced.is_err() {
        // Renaming over an existing file can fail on RDP-shared drives.
        fs::write(path, &text)?;
    }
    if age >= BACKDATE_AFTER
        && let Some(time) = modified(path).and_then(|written| written.checked_sub(age))
    {
        // On failure the file keeps its write time, which is still a valid state.
        let _ = File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(time));
    }
    Ok(())
}

/// Appends to `~/.agent-busylight/watch.log`, for troubleshooting; starts it
/// afresh once it grows past `LOG_LIMIT`.
fn log(message: &str) {
    use std::io::Write;
    let path = sessions::data_dir().join("watch.log");
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > LOG_LIMIT) {
        let _ = fs::remove_file(&path);
    }
    let seconds = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if let Ok(mut file) = File::options().create(true).append(true).open(path) {
        let _ = writeln!(file, "{seconds} {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str) -> Option<Action> {
        action_for(text.as_bytes())
    }

    #[test]
    fn reads_the_events_that_matter() {
        assert_eq!(
            line(r#"{"type":"user.message","data":{}}"#),
            Some(Action::Set(Light::Busy))
        );
        assert_eq!(line(r#"{"type":"abort","data":{}}"#), Some(Action::Set(Light::Idle)));
        assert_eq!(line(r#"{"type":"session.shutdown","data":{}}"#), Some(Action::End));
        assert_eq!(
            line(r#"{"type":"hook.start","data":{"hookType":"agentStop","input":{}}}"#),
            Some(Action::Set(Light::Idle))
        );
        assert_eq!(
            line(
                r#"{"type":"hook.start","data":{"hookType":"preToolUse","input":{"toolCalls":[{"name":"ask_user"}]}}}"#
            ),
            Some(Action::Set(Light::Attention))
        );
        assert_eq!(
            line(
                r#"{"type":"hook.start","data":{"hookType":"notification","input":{"notificationType":"permission_prompt"}}}"#
            ),
            Some(Action::Set(Light::Attention))
        );
        assert_eq!(line(r#"{"type":"assistant.turn_end","data":{}}"#), None);
        assert_eq!(
            line(r#"{"type":"hook.start","data":{"hookType":"userPromptTransformed"}}"#),
            None
        );
        assert_eq!(line("not json"), None);
    }

    #[test]
    fn follows_a_log_until_the_hook_takes_over() {
        let base = std::env::temp_dir().join(format!("agent-busylight-watch-{}", std::process::id()));
        let (logs, states) = (base.join("session-state"), base.join("sessions"));
        let chat_dir = logs.join("chat-1");
        fs::create_dir_all(&chat_dir).unwrap();
        let log = chat_dir.join(EVENTS_FILE);
        let output = Output {
            dir: states.clone(),
            prefix: String::new(),
            paused: false,
        };
        let state = states.join(hook::file_name("chat-1"));
        let mut chats = Chats::new();
        let append = |text: &str| {
            use std::io::Write;
            let mut file = File::options().create(true).append(true).open(&log).unwrap();
            file.write_all(text.as_bytes()).unwrap();
        };
        let scan_now = |chats: &mut Chats| scan(&logs, chats, &output);

        append("{\"type\":\"user.message\",\"data\":{}}\n{\"type\":\"hook.start\",\"da");
        scan_now(&mut chats);
        assert_eq!(fs::read_to_string(&state).unwrap(), "busy\n");
        // Fresh enough for the finish blink.
        let age = SystemTime::now()
            .duration_since(modified(&state).unwrap())
            .unwrap_or_default();
        assert!(age < Duration::from_secs(2), "{age:?}");

        // Its time changing behind our back (as over RDP drive sharing) doesn't
        // make it the hook's.
        File::options()
            .write(true)
            .open(&state)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(1))
            .unwrap();
        // The incomplete line is read once it's finished.
        append("ta\":{\"hookType\":\"agentStop\",\"input\":{}}}\n");
        scan_now(&mut chats);
        assert!(!chats["chat-1"].hooked);
        assert_eq!(fs::read_to_string(&state).unwrap(), "idle\n");

        // The hook writes the state itself: the log is no longer read.
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&state, "attention").unwrap();
        append("{\"type\":\"user.message\",\"data\":{}}\n");
        scan_now(&mut chats);
        assert!(chats["chat-1"].hooked);
        append("{\"type\":\"session.shutdown\",\"data\":{}}\n");
        scan_now(&mut chats);
        assert_eq!(fs::read_to_string(&state).unwrap(), "attention");

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn clears_a_chat_whose_folder_was_deleted() {
        let base = std::env::temp_dir().join(format!("agent-busylight-deleted-{}", std::process::id()));
        let (logs, states) = (base.join("session-state"), base.join("sessions"));
        for id in ["side", "hooked"] {
            fs::create_dir_all(logs.join(id)).unwrap();
            fs::write(
                logs.join(id).join(EVENTS_FILE),
                "{\"type\":\"user.message\",\"data\":{}}\n",
            )
            .unwrap();
        }
        let output = Output {
            dir: states.clone(),
            prefix: String::new(),
            paused: false,
        };
        let mut chats = Chats::new();
        scan(&logs, &mut chats, &output);
        let (side, hooked) = (
            states.join(hook::file_name("side")),
            states.join(hook::file_name("hooked")),
        );
        assert_eq!(fs::read_to_string(&side).unwrap(), "busy\n");
        // A hook took over this one: its state isn't the watcher's to clear.
        fs::write(&hooked, "busy").unwrap();

        fs::remove_dir_all(logs.join("side")).unwrap();
        fs::remove_dir_all(logs.join("hooked")).unwrap();
        scan(&logs, &mut chats, &output);
        assert!(!side.exists());
        assert_eq!(fs::read_to_string(&hooked).unwrap(), "busy");

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn backdates_a_quiet_log_and_replaces_an_old_state() {
        let base = std::env::temp_dir().join(format!("agent-busylight-backdate-{}", std::process::id()));
        let (logs, states) = (base.join("session-state"), base.join("sessions"));
        fs::create_dir_all(logs.join("chat-2")).unwrap();
        fs::create_dir_all(&states).unwrap();
        let log = logs.join("chat-2").join(EVENTS_FILE);
        fs::write(&log, "{\"type\":\"user.message\",\"data\":{}}\n").unwrap();
        let ten_minutes = Duration::from_secs(600);
        let then = SystemTime::now() - ten_minutes;
        File::options()
            .write(true)
            .open(&log)
            .unwrap()
            .set_modified(then)
            .unwrap();
        // Left by an earlier run: not a sign that a hook runs.
        let state = states.join(hook::file_name("chat-2"));
        fs::write(&state, "idle").unwrap();
        let output = Output {
            dir: states,
            prefix: String::new(),
            paused: false,
        };
        let mut chats = Chats::new();
        scan(&logs, &mut chats, &output);

        assert!(!chats["chat-2"].hooked);
        assert_eq!(fs::read_to_string(&state).unwrap(), "busy\n");
        let age = SystemTime::now().duration_since(modified(&state).unwrap()).unwrap();
        assert!(age > ten_minutes - Duration::from_secs(5), "{age:?}");

        fs::remove_dir_all(base).unwrap();
    }
}
