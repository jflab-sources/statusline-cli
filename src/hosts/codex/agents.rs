// Built-in Codex subagent snapshot watcher reading state_5.sqlite, thread_history_1.sqlite,
// and incremental rollout JSONL files.
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::agents::{Agent, label, last_group, snapshot};
use crate::hosts::HostEnv;

struct ChildTurn {
    agent: Agent,
    rollout: PathBuf,
}

fn query(home: &Path, parent: &str) -> rusqlite::Result<Vec<ChildTurn>> {
    let db = Connection::open_with_flags(home.join("state_5.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute("ATTACH DATABASE ?1 AS history", [home.join("thread_history_1.sqlite").to_string_lossy().as_ref()])?;
    let mut stmt = db.prepare("
        SELECT coalesce(t.title,''),
               coalesce(t.model,''), coalesce(t.reasoning_effort,''), h.status, h.started_at,
               h.completed_at, h.duration_ms, t.rollout_path, t.id,
               coalesce(nullif(t.agent_path,''), nullif(t.agent_nickname,''), t.name, '')
          FROM thread_spawn_edges e JOIN threads t ON t.id = e.child_thread_id
          JOIN history.thread_turns h ON h.rowid = (
              SELECT rowid FROM history.thread_turns WHERE thread_id = t.id
              ORDER BY rollout_ordinal DESC LIMIT 1)
         WHERE e.parent_thread_id = ?1 AND h.started_at IS NOT NULL
         ORDER BY h.started_at, t.created_at_ms, t.id")?;
    let rows = stmt.query_map([parent], |row| {
        let subject: String = row.get(0)?;
        let start = row.get::<_, i64>(4)?.saturating_mul(1000);
        let duration: Option<i64> = row.get(6)?;
        let ended: Option<i64> = row.get(5)?;
        let status: String = row.get(3)?;
        let end = match status.as_str() {
            "inProgress" => None,
            _ => Some(duration.map(|d| start.saturating_add(d)).or(ended.map(|s| s.saturating_mul(1000))).unwrap_or(start)),
        };
        let name = row.get_ref(9)?.as_str()?;
        let name = name.strip_prefix("/root/").unwrap_or(name);
        Ok(ChildTurn {
            agent: Agent {
                id: row.get(8)?, name: label(name, 48), subject: label(&subject, 48),
                model: label(row.get_ref(1)?.as_str()?, 64), reasoning: label(row.get_ref(2)?.as_str()?, 16),
                status, started_at_ms: start, ended_at_ms: end, used_tokens: None, context_window: None,
            },
            rollout: PathBuf::from(row.get::<_, String>(7)?),
        })
    })?;
    let mut turns = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    let (first, _) = last_group(turns.iter().map(|t| &t.agent));
    Ok(turns.split_off(first))
}

#[derive(Default)]
struct Usage {
    offset: u64,
    used: Option<u64>,
    window: Option<u64>,
}

impl Usage {
    fn update(&mut self, path: &Path) -> std::io::Result<()> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        if size < self.offset { *self = Self::default(); }
        if size == self.offset { return Ok(()); }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            // Writer may still be flushing this line; pick it up on the next read.
            if buf.last() != Some(&b'\n') { break; }
            self.offset += n as u64;
            if !buf.windows(13).any(|w| w == b"\"token_count\"") { continue; }
            let Ok(record) = serde_json::from_slice::<Value>(&buf) else { continue };
            let payload = &record["payload"];
            if record["type"] != "event_msg" || payload["type"] != "token_count" { continue; }
            let info = &payload["info"];
            if let Some(used) = info.pointer("/last_token_usage/total_tokens").and_then(Value::as_u64) {
                self.used = Some(used);
                self.window = info["model_context_window"].as_u64();
            }
        }
        Ok(())
    }
}

fn collect(home: &Path, parent: &str, usage: &mut HashMap<PathBuf, Usage>) -> rusqlite::Result<Vec<Agent>> {
    let turns = query(home, parent)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
    let visible = turns.iter().any(|t| t.agent.visible_at(now));
    usage.retain(|path, _| turns.iter().any(|turn| &turn.rollout == path));
    Ok(turns.into_iter().map(|mut turn| {
        let counter = usage.entry(turn.rollout.clone()).or_default();
        if visible { let _ = counter.update(&turn.rollout); }
        turn.agent.used_tokens = counter.used;
        turn.agent.context_window = counter.window;
        turn.agent
    }).collect())
}

/// Built-in provider following the same stdout and EOF contract as plugin streams.
pub fn watch() -> i32 {
    let Ok(parent) = std::env::var("STATUSLINE_KEY") else { return 2 };
    if parent.is_empty() { return 2; }
    let home = std::env::var_os("CODEX_SQLITE_HOME").map(PathBuf::from).or_else(|| Some(super::codex_home(&HostEnv::new())));
    let Some(home) = home else { return 1 };
    let (done, eof) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
        let _ = done.send(());
    });
    let mut usage = HashMap::new();
    let mut previous = None;
    let mut stdout = io::stdout().lock();
    loop {
        let agents = collect(&home, &parent, &mut usage).unwrap_or_default();
        let value = snapshot(&parent, &agents);
        if previous.as_ref() != Some(&value) {
            if writeln!(stdout, "{value}").and_then(|_| stdout.flush()).is_err() { break; }
            previous = Some(value);
        }
        if eof.recv_timeout(Duration::from_secs(1)) != Err(RecvTimeoutError::Timeout) { break; }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_last_child_turn_and_incremental_context() {
        let dir = std::env::temp_dir().join(format!("statusline-agents-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Connection::open(dir.join("state_5.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE threads(id, name, title, agent_path, agent_nickname, model,
          reasoning_effort, rollout_path, created_at_ms);
          CREATE TABLE thread_spawn_edges(parent_thread_id, child_thread_id);
          INSERT INTO threads VALUES ('child',NULL,'','/root/review',NULL,'sol','low','log',1);
          INSERT INTO thread_spawn_edges VALUES ('parent','child');").unwrap();
        let history = Connection::open(dir.join("thread_history_1.sqlite")).unwrap();
        history.execute_batch("CREATE TABLE thread_turns(thread_id,rollout_ordinal,status,started_at,
          completed_at,duration_ms);
          INSERT INTO thread_turns VALUES ('child',1,'completed',1,3,2000),
                                         ('child',2,'inProgress',4,NULL,NULL);").unwrap();
        assert!(query(&dir, "other").unwrap().is_empty());
        let agents = query(&dir, "parent").unwrap();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].agent.name, "review");
        assert!(agents[0].agent.subject.is_empty());
        assert_eq!(agents[0].agent.started_at_ms, 4000);

        let path = dir.join(&agents[0].rollout);
        let mut file = File::create(&path).unwrap();
        let event = |n| serde_json::json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "last_token_usage":{"total_tokens":n},"model_context_window":200000}}});
        writeln!(file, "{}", event(10_000)).unwrap();
        write!(file, "{}", event(20_000)).unwrap();
        let mut usage = Usage::default();
        usage.update(&path).unwrap();
        assert_eq!((usage.used, usage.window), (Some(10_000), Some(200_000)));
        writeln!(file).unwrap();
        usage.update(&path).unwrap();
        assert_eq!((usage.used, usage.window), (Some(20_000), Some(200_000)));
        drop((db, history, file));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
