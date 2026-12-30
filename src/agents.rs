// Общий формат снимка для запускающих плагинов и встроенного источника Codex.
use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::stream::MAX_LINE;

const GRACE_MS: i64 = 3000;
const FOOTER_AGENT_ROWS: usize = 2;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Agent {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub subject: String,
    pub status: String,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub reasoning: String,
    pub used_tokens: Option<u64>,
    pub context_window: Option<u64>,
}

pub fn snapshot(parent: &str, agents: &[Agent]) -> String {
    let mut text = format!(r#"{{"version":1,"threadId":{},"agents":["#, json!(parent));
    // Если вся группа не помещается в строку протокола, оставляем активные
    // ходы, затем последние завершённые. Порядок вывода задаёт общий рендерер.
    let mut rows: Vec<_> = agents.iter().collect();
    rows.sort_by_key(|a| std::cmp::Reverse(a.ended_at_ms.unwrap_or(i64::MAX)));
    for agent in rows {
        let row = serde_json::to_string(agent).expect("agent JSON");
        if text.len() + row.len() + 3 > MAX_LINE { continue; }
        text.push_str(&row);
        text.push(',');
    }
    if text.ends_with(',') { text.pop(); }
    text.push_str("]}");
    text
}

pub fn read_snapshot(mut value: Value, parent: &str) -> Vec<Agent> {
    if value["version"].as_u64() != Some(1) || value["threadId"].as_str() != Some(parent) {
        return Vec::new();
    }
    let Some(rows) = value.get_mut("agents").and_then(Value::as_array_mut) else { return Vec::new() };
    let mut ids = HashSet::new();
    rows.drain(..).filter_map(|row| serde_json::from_value::<Agent>(row).ok()).filter(|a| {
        let valid_end = match a.ended_at_ms {
            None => a.status == "inProgress",
            Some(end) => a.status != "inProgress" && end >= a.started_at_ms,
        };
        valid_end && a.started_at_ms >= 0 && !a.id.is_empty() && ids.insert(a.id.clone())
    }).collect()
}

pub(crate) fn label(raw: &str, limit: usize) -> String {
    let mut chars = raw.trim().chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut text: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() { text.push('…'); }
    text
}

impl Agent {
    pub fn visible_at(&self, now: i64) -> bool {
        self.ended_at_ms.is_none_or(|end| now < end.saturating_add(GRACE_MS))
    }

    fn line(&self, index: usize, last: bool, now: i64, color: bool) -> String {
        let branch = if last { "└──" } else { "├──" };
        let (mark, sgr) = match self.status.as_str() {
            "completed" => ("✓", 32),
            "inProgress" => ("●", 36),
            "failed" | "interrupted" => ("×", 31),
            _ => ("?", 33),
        };
        let mark = if color { format!("\x1b[{sgr}m{mark}\x1b[0m") } else { mark.into() };
        let elapsed = self.ended_at_ms.unwrap_or(now).saturating_sub(self.started_at_ms).max(0) / 1000;
        let mut model = label(&self.model, 64);
        if !model.is_empty() && !self.reasoning.is_empty() {
            model.push('/');
            model.push_str(&label(&self.reasoning, 16));
        }
        if model.is_empty() { model.push('—'); }
        let format = |v| crate::filters::tokens(v as f64, false);
        let context = match (self.used_tokens, self.context_window) {
            (Some(used), Some(window)) => format!("{}/{}", format(used), format(window)),
            (Some(used), _) => format(used),
            _ => "—".into(),
        };
        let mut name = label(&self.name, 48);
        if name.is_empty() {
            name = format!("agent {}", index + 1);
        }
        let subject = label(&self.subject, 48);
        if !subject.is_empty() {
            name.push_str(": ");
            name.push_str(&subject);
        }
        format!("{branch} 󰭆 {name} {mark} [{model}] {context} {}:{:02}",
            elapsed / 60, elapsed % 60)
    }
}

/// Граница последней группы в порядке запуска. Перекрывающиеся ходы видны вместе.
pub fn last_group<'a>(ordered: impl Iterator<Item = &'a Agent>) -> (usize, i64) {
    let mut first = 0;
    let mut last_end: i64 = 0;
    for (i, agent) in ordered.enumerate() {
        if agent.started_at_ms >= last_end.saturating_add(GRACE_MS) {
            first = i;
        }
        last_end = last_end.max(agent.ended_at_ms.unwrap_or(i64::MAX));
    }
    (first, last_end)
}

pub fn lines(mut agents: Vec<Agent>, now: i64, color: bool) -> Vec<String> {
    agents.sort_by_key(|a| a.started_at_ms);
    let (first, last_end) = last_group(agents.iter());
    if now >= last_end.saturating_add(GRACE_MS) { return Vec::new(); }
    let mut stack: Vec<_> = agents[first..].iter().enumerate().collect();
    stack.sort_by_key(|(_, agent)| {
        let time = agent.ended_at_ms.unwrap_or(agent.started_at_ms);
        (agent.ended_at_ms.is_none(), time)
    });
    let visible = &stack[stack.len().saturating_sub(FOOTER_AGENT_ROWS)..];
    visible.iter().enumerate()
        .map(|(position, &(start_index, agent))| {
            agent.line(start_index, position + 1 == visible.len(), now, color)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, start: i64, end: Option<i64>) -> Value {
        json!({
            "id":id, "subject":id, "status":if end.is_some() { "completed" } else { "inProgress" },
            "startedAtMs":start, "endedAtMs":end, "model":"model", "reasoning":"high"
        })
    }

    #[test]
    fn group_spans_providers_and_expires_together() {
        let batch = |end| {
            let mut agents = read_snapshot(json!({"version":1,"threadId":"p","agents":[
                row("previous", 0, Some(1000)), row("review", 6000, Some(9000))
            ]}), "p");
            agents.extend(read_snapshot(json!({"version":1,"threadId":"p","agents":[row("tests", 7000, end)]}), "p"));
            agents
        };
        assert_eq!(lines(batch(None), 30_000, false), [
            "├── 󰭆 agent 1: review ✓ [model/high] — 0:03", "└── 󰭆 agent 2: tests ● [model/high] — 0:23"
        ]);
        assert_eq!(lines(batch(Some(30_000)), 32_999, false).len(), 2);
        assert!(lines(batch(Some(30_000)), 33_000, false).is_empty());
    }

    #[test]
    fn footer_keeps_the_bottom_two_agents_as_the_group_finishes() {
        let render = |ends: [Option<i64>; 4], now| {
            let rows: Vec<_> = ends.into_iter().enumerate().map(|(i, end)| {
                let number = i + 1;
                row(&format!("worker {number}"), number as i64 * 1000, end)
            }).collect();
            let agents = read_snapshot(json!({"version":1, "threadId":"p", "agents":rows}), "p");
            lines(agents, now, false)
        };
        assert_eq!(render([None; 4], 4500), [
            "├── 󰭆 agent 3: worker 3 ● [model/high] — 0:01",
            "└── 󰭆 agent 4: worker 4 ● [model/high] — 0:00",
        ]);
        assert_eq!(render([None, None, Some(6000), Some(5000)], 6000), [
            "├── 󰭆 agent 1: worker 1 ● [model/high] — 0:05",
            "└── 󰭆 agent 2: worker 2 ● [model/high] — 0:04",
        ]);
        assert_eq!(render([Some(7000), None, Some(6000), Some(5000)], 7000), [
            "├── 󰭆 agent 1: worker 1 ✓ [model/high] — 0:06",
            "└── 󰭆 agent 2: worker 2 ● [model/high] — 0:05",
        ]);
        let finished = [Some(7000), Some(8000), Some(6000), Some(5000)];
        assert_eq!(render(finished, 10_999), [
            "├── 󰭆 agent 1: worker 1 ✓ [model/high] — 0:06",
            "└── 󰭆 agent 2: worker 2 ✓ [model/high] — 0:06",
        ]);
        assert!(render(finished, 11_000).is_empty());
    }

    #[test]
    fn large_native_batch_fits_one_stream_record_and_keeps_active_turns() {
        let mut rows = (0..600).map(|i| row(&format!("finished-{i}"), 1000, Some(2000))).collect::<Vec<_>>();
        rows.push(row("active", 1500, None));
        let agents = read_snapshot(json!({"version":1, "threadId":"p", "agents":rows}), "p");
        let encoded = snapshot("p", &agents);
        assert!(encoded.len() < MAX_LINE);
        let kept = read_snapshot(serde_json::from_str(&encoded).unwrap(), "p");
        assert!(kept.len() < agents.len() && kept.iter().any(|a| a.id == "active"));
    }

    #[test]
    fn rejects_foreign_snapshots_and_skips_bad_rows() {
        let good = row("one", 0, None);
        let mut v = json!({"version":1, "threadId":"p", "agents":[null, row("bad",2,Some(1)), good, good]});
        assert_eq!(read_snapshot(v.clone(), "p").len(), 1);
        assert!(read_snapshot(v.clone(), "other").is_empty());
        v["version"] = json!(2);
        assert!(read_snapshot(v, "p").is_empty());
    }
}
