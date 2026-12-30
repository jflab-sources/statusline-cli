// Normalization of Antigravity CLI (`quota`) buckets into `rate_limits`
// (`five_hour` and `seven_day`), consumed by `bundled/limits`.

use serde_json::{Map, Value, json};

use crate::hosts::HostEnv;

const FIVE_HOUR_CUTOFF_SECS: f64 = 6.0 * 3600.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Window {
    FiveHour,
    SevenDay,
}

struct ParsedBucket {
    used_percentage: f64,
    resets_at: Option<f64>,
    reset_in_seconds: Option<f64>,
}

/// If JSON lacks `rate_limits` but has `quota` / `quotas`, return a copy with `rate_limits` populated.
pub fn normalize(input: &Value, env: &HostEnv, now: f64) -> Option<Value> {
    normalize_with(input, now, || settings_orchestrator(env))
}

fn normalize_with(input: &Value, now: f64, settings: impl FnOnce() -> Option<String>) -> Option<Value> {
    if has_rate_limits(input) {
        return None;
    }
    let quota = input.get("quota").or_else(|| input.get("quotas"))?.as_object()?;

    if let Some(bucket_id) = input
        .pointer("/model/quota_bucket")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Some(limits) = map_quota_by_bucket(quota, bucket_id, now)
    {
        let mut out = input.clone();
        out["rate_limits"] = Value::Object(limits);
        return Some(out);
    }

    let mut text = model_text(input.get("model"));
    if text.contains("orchestrator")
        && let Some(real) = payload_orchestrator(input).or_else(settings)
    {
        text = real;
    }
    let limits = map_quota(quota, &text, now);
    if limits.is_empty() {
        return None;
    }
    let mut out = input.clone();
    out["rate_limits"] = Value::Object(limits);
    Some(out)
}

fn has_rate_limits(input: &Value) -> bool {
    let Some(limits) = input.get("rate_limits").and_then(Value::as_object) else {
        return false;
    };
    ["five_hour", "seven_day"]
        .iter()
        .any(|k| limits.get(*k).and_then(|w| w.get("used_percentage")).is_some_and(|v| !v.is_null()))
}

fn window_key(w: Window) -> &'static str {
    match w {
        Window::FiveHour => "five_hour",
        Window::SevenDay => "seven_day",
    }
}

fn bucket_family(id_lower: &str) -> Option<&str> {
    const TOKENS: &[&str] = &["five-hour", "five_hour", "5h", "seven-day", "seven_day", "weekly", "week", "7d"];
    for token in TOKENS {
        if let Some(head) = id_lower.strip_suffix(token)
            && let Some(prefix) = head.strip_suffix('-').or_else(|| head.strip_suffix('_'))
            && !prefix.is_empty()
        {
            return Some(prefix);
        }
    }
    None
}

/// Resolve `rate_limits` directly from `model.quota_bucket` (agy >= 1.6.5),
/// also attaching the sibling window bucket of the same family if present.
fn map_quota_by_bucket(quota: &Map<String, Value>, bucket_id: &str, now: f64) -> Option<Map<String, Value>> {
    let (actual_key, primary) = if let Some((k, raw)) = quota.get_key_value(bucket_id) {
        (k.as_str(), parse_bucket(raw.as_object()?, now)?)
    } else {
        let mut matches: Vec<(&str, ParsedBucket)> = quota
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(bucket_id))
            .filter_map(|(k, raw)| Some((k.as_str(), parse_bucket(raw.as_object()?, now)?)))
            .collect();
        matches.sort_by(|a, b| a.0.cmp(b.0));
        matches.into_iter().next()?
    };
    let primary_window = classify_window(actual_key, primary.reset_in_seconds).unwrap_or(Window::FiveHour);

    let mut limits = Map::new();
    limits.insert(window_key(primary_window).into(), to_limit_value(&primary));

    let primary_lower = actual_key.to_ascii_lowercase();
    if let Some(family) = bucket_family(&primary_lower) {
        let other_window = match primary_window {
            Window::FiveHour => Window::SevenDay,
            Window::SevenDay => Window::FiveHour,
        };
        let mut siblings: Vec<(String, &str, ParsedBucket)> = quota
            .iter()
            .filter_map(|(id, val)| {
                let id_lower = id.to_ascii_lowercase();
                if id_lower == primary_lower || bucket_family(&id_lower) != Some(family) {
                    return None;
                }
                let parsed = parse_bucket(val.as_object()?, now)?;
                (classify_window(id, parsed.reset_in_seconds) == Some(other_window))
                    .then_some((id_lower, id.as_str(), parsed))
            })
            .collect();
        siblings.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        if let Some((_, _, sibling)) = siblings.into_iter().next() {
            limits.insert(window_key(other_window).into(), to_limit_value(&sibling));
        }
    }

    Some(limits)
}

fn map_quota(quota: &Map<String, Value>, model_text: &str, now: f64) -> Map<String, Value> {
    let mut limits = Map::new();

    if let Some(parsed) = parse_bucket(quota, now) {
        let key = match parsed.reset_in_seconds {
            Some(secs) if secs > FIVE_HOUR_CUTOFF_SECS => "seven_day",
            _ => "five_hour",
        };
        limits.insert(key.into(), to_limit_value(&parsed));
        return limits;
    }

    let mut five_hour: Vec<(String, ParsedBucket)> = Vec::new();
    let mut seven_day: Vec<(String, ParsedBucket)> = Vec::new();

    for (id, raw) in quota {
        let Some(bucket) = raw.as_object() else { continue };
        let Some(parsed) = parse_bucket(bucket, now) else { continue };
        match classify_window(id, parsed.reset_in_seconds) {
            Some(Window::FiveHour) => five_hour.push((id.to_ascii_lowercase(), parsed)),
            Some(Window::SevenDay) => seven_day.push((id.to_ascii_lowercase(), parsed)),
            None => {}
        }
    }

    let prefixes = preferred_prefixes(model_text);
    if let Some(bucket) = pick_bucket(five_hour, prefixes) {
        limits.insert("five_hour".into(), to_limit_value(&bucket));
    }
    if let Some(bucket) = pick_bucket(seven_day, prefixes) {
        limits.insert("seven_day".into(), to_limit_value(&bucket));
    }
    limits
}

fn has_token(text: &str, token: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric()).any(|part| part == token)
}

fn model_text(model: Option<&Value>) -> String {
    model
        .and_then(|m| {
            let combined = if let Some(s) = m.as_str() {
                s.to_ascii_lowercase()
            } else {
                let id = m.get("id").and_then(Value::as_str).unwrap_or("");
                let name = m.get("display_name").and_then(Value::as_str).unwrap_or("");
                format!("{id} {name}").to_ascii_lowercase()
            };
            let combined = combined.trim().to_owned();
            (!combined.is_empty()).then_some(combined)
        })
        .unwrap_or_default()
}

fn orchestrator_model_from(v: &Value) -> Option<String> {
    ["planner", "executor"]
        .iter()
        .map(|key| model_text(v.get(*key)))
        .find(|text| !text.is_empty())
}

fn payload_orchestrator(input: &Value) -> Option<String> {
    input
        .get("orchestrator")
        .and_then(orchestrator_model_from)
        .or_else(|| input.get("model").filter(|m| m.is_object()).and_then(orchestrator_model_from))
}

fn settings_orchestrator(env: &HostEnv) -> Option<String> {
    let raw = std::fs::read(super::cli_dir(env).join("settings.json")).ok()?;
    let settings: Value = serde_json::from_slice(&raw).ok()?;
    orchestrator_model_from(settings.get("orchestrator")?)
}

fn preferred_prefixes(text: &str) -> &'static [&'static str] {
    if ["claude", "opus", "sonnet", "haiku", "anthropic"].iter().any(|k| text.contains(k)) {
        &["claude", "3p", "gemini"]
    } else if ["gpt", "openai", "codex", "3p"].iter().any(|k| text.contains(k))
        || ["o1", "o3", "o4"].iter().any(|t| has_token(text, t))
    {
        &["3p", "gemini"]
    } else {
        &["gemini", "3p"]
    }
}

fn pick_bucket(mut candidates: Vec<(String, ParsedBucket)>, prefixes: &[&str]) -> Option<ParsedBucket> {
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    for prefix in prefixes {
        if let Some(pos) = candidates.iter().position(|(id, _)| id.starts_with(prefix)) {
            return Some(candidates.swap_remove(pos).1);
        }
    }
    Some(candidates.into_iter().next().expect("non-empty").1)
}

fn classify_window(id: &str, reset_in_seconds: Option<f64>) -> Option<Window> {
    let lower = id.to_ascii_lowercase();
    if lower.contains("5h") || lower.contains("five_hour") || lower.contains("five-hour") {
        return Some(Window::FiveHour);
    }
    if lower.contains("week") || lower.contains("7d") || lower.contains("seven_day") || lower.contains("seven-day") {
        return Some(Window::SevenDay);
    }
    reset_in_seconds.map(|secs| {
        if secs > FIVE_HOUR_CUTOFF_SECS { Window::SevenDay } else { Window::FiveHour }
    })
}

fn num(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|n| n.is_finite()),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|n| n.is_finite()),
        _ => None,
    }
}

fn parse_bucket(bucket: &Map<String, Value>, now: f64) -> Option<ParsedBucket> {
    if bucket.get("disabled") == Some(&Value::Bool(true)) {
        return None;
    }
    let used_percentage = if let Some(frac) = num(bucket.get("remaining_fraction"))
        .or_else(|| num(bucket.get("remaining_amount")).filter(|&v| (0.0..=1.0).contains(&v)))
    {
        ((1.0 - frac.clamp(0.0, 1.0)) * 10_000.0).round() / 100.0
    } else if let Some(used) = num(bucket.get("used_percentage")) {
        used.clamp(0.0, 100.0)
    } else {
        return None;
    };

    let raw_reset_secs = num(bucket.get("reset_in_seconds"));
    let parsed_reset_time = bucket.get("reset_time").and_then(Value::as_str).and_then(parse_iso8601_utc);

    let (resets_at, reset_in_seconds) = match raw_reset_secs {
        Some(secs) if secs > 0.0 => (Some(now + secs), Some(secs)),
        _ => match parsed_reset_time {
            Some(ts) => (Some(ts), Some((ts - now).max(0.0))),
            None if raw_reset_secs == Some(0.0) && used_percentage > 0.0 => (Some(now), Some(0.0)),
            None => (None, raw_reset_secs),
        },
    };

    Some(ParsedBucket { used_percentage, resets_at, reset_in_seconds })
}

fn to_limit_value(parsed: &ParsedBucket) -> Value {
    match parsed.resets_at {
        Some(resets_at) => json!({ "used_percentage": parsed.used_percentage, "resets_at": resets_at }),
        None => json!({ "used_percentage": parsed.used_percentage }),
    }
}

fn parse_iso8601_utc(src: &str) -> Option<f64> {
    let trimmed = src.trim();
    let body = trimmed.strip_suffix('Z').or_else(|| trimmed.strip_suffix("+00:00"))?;
    let (date, time) = body.split_once('T')?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let time = time.split('.').next()?;
    let mut t = time.split(':');
    let hour: u32 = t.next()?.parse().ok()?;
    let minute: u32 = t.next()?.parse().ok()?;
    let second: u32 = t.next()?.parse().ok()?;
    if t.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some((days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)) as f64)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_antigravity_gemini_and_3p_buckets_by_active_model() {
        let now = 1_793_350_000.0;
        let env = HostEnv::new();
        let payload = json!({
            "product": "antigravity",
            "model": { "id": "Gemini 4 Neon", "display_name": "Gemini 4 Neon", "effort": "high" },
            "quota": {
                "gemini-5h": { "remaining_fraction": 0.72, "reset_in_seconds": 8100 },
                "gemini-weekly": { "remaining_fraction": 0.9378, "reset_in_seconds": 560580 },
                "3p-5h": { "remaining_fraction": 0.2, "reset_in_seconds": 3600 },
                "3p-weekly": { "remaining_fraction": 0.5, "reset_in_seconds": 400000 }
            }
        });
        let out = normalize(&payload, &env, now).unwrap();
        assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], 28.0);
        assert_eq!(out["rate_limits"]["five_hour"]["resets_at"], now + 8100.0);
        assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], 6.22);
        assert_eq!(out["rate_limits"]["seven_day"]["resets_at"], now + 560580.0);

        let mut claude_model = payload.clone();
        claude_model["model"] = json!({ "id": "claude-opus-5", "display_name": "Claude Opus 5" });
        let out = normalize(&claude_model, &env, now).unwrap();
        assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], 80.0);
        assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], 50.0);
    }

    #[test]
    fn skips_disabled_buckets_and_preserves_existing_rate_limits() {
        let now = 1_793_350_000.0;
        let env = HostEnv::new();
        let disabled = json!({
            "quota": { "gemini-5h": { "remaining_fraction": 0.5, "disabled": true } }
        });
        assert!(normalize(&disabled, &env, now).is_none());

        let existing = json!({
            "rate_limits": { "five_hour": { "used_percentage": 15 } },
            "quota": { "gemini-5h": { "remaining_fraction": 0.1 } }
        });
        assert!(normalize(&existing, &env, now).is_none());
    }

    #[test]
    fn parses_iso8601_reset_time_when_reset_in_seconds_missing() {
        assert_eq!(parse_iso8601_utc("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(parse_iso8601_utc("2026-07-06T07:50:32.123Z"), Some(20_640.0 * 86_400.0 + 7.0 * 3600.0 + 50.0 * 60.0 + 32.0));
        let now = 20_640.0 * 86_400.0;
        let env = HostEnv::new();
        let payload = json!({
            "quota": {
                "gemini-weekly": { "remaining_fraction": 1.0, "reset_time": "2026-07-06T07:50:32Z" }
            }
        });
        let out = normalize(&payload, &env, now).unwrap();
        assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], 0.0);
        assert_eq!(out["rate_limits"]["seven_day"]["resets_at"], now + 7.0 * 3600.0 + 50.0 * 60.0 + 32.0);
    }

    #[test]
    fn orchestrator_and_third_party_models_select_expected_buckets() {
        let now = 1_793_350_000.0;
        let env = HostEnv::new();
        let base_quota = json!({
            "gemini-5h": { "remaining_fraction": 0.72, "reset_in_seconds": 8100 },
            "gemini-weekly": { "remaining_fraction": 0.90, "reset_in_seconds": 560580 },
            "3p-5h": { "remaining_fraction": 0.20, "reset_in_seconds": 3600 },
            "3p-weekly": { "remaining_fraction": 0.50, "reset_in_seconds": 400000 }
        });

        let orchestrator = json!({
            "product": "antigravity",
            "model": { "id": "Orchestrator", "display_name": "Orchestrator" },
            "quota": base_quota
        });
        let out = normalize_with(&orchestrator, now, || None).unwrap();
        assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], 28.0);
        assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], 10.0);

        let orchestrator_str = json!({
            "product": "antigravity",
            "model": "Orchestrator",
            "quota": base_quota
        });
        let out = normalize_with(&orchestrator_str, now, || None).unwrap();
        assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], 28.0);
        assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], 10.0);

        let gpt = json!({
            "product": "antigravity",
            "model": { "id": "GPT-5", "display_name": "GPT-5" },
            "quota": base_quota
        });
        let out = normalize(&gpt, &env, now).unwrap();
        assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], 80.0);
        assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], 50.0);

        let o3 = json!({
            "product": "antigravity",
            "model": { "id": "o3", "display_name": "o3" },
            "quota": base_quota
        });
        let out = normalize(&o3, &env, now).unwrap();
        assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], 80.0);
        assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], 50.0);

        let claude = json!({
            "product": "antigravity",
            "model": { "id": "claude-opus-5", "display_name": "Claude Opus 5" },
            "quota": base_quota
        });
        let out = normalize(&claude, &env, now).unwrap();
        assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], 80.0);
        assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], 50.0);

        let claude_dedicated = json!({
            "product": "antigravity",
            "model": { "id": "claude-opus-5", "display_name": "Claude Opus 5" },
            "quota": {
                "claude-5h": { "remaining_fraction": 0.40, "reset_in_seconds": 3600 },
                "claude-weekly": { "remaining_fraction": 0.60, "reset_in_seconds": 400000 },
                "3p-5h": { "remaining_fraction": 0.20, "reset_in_seconds": 3600 },
                "3p-weekly": { "remaining_fraction": 0.50, "reset_in_seconds": 400000 }
            }
        });
        let out = normalize(&claude_dedicated, &env, now).unwrap();
        assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], 60.0);
        assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], 40.0);

        let pro3 = json!({
            "product": "antigravity",
            "model": { "id": "pro3", "display_name": "pro3" },
            "quota": base_quota
        });
        let out = normalize(&pro3, &env, now).unwrap();
        assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], 28.0);
        assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], 10.0);
    }

    #[test]
    fn orchestrator_uses_planner_bucket() {
        let now = 1_793_350_000.0;
        let base_quota = json!({
            "gemini-5h": { "remaining_fraction": 0.72, "reset_in_seconds": 8100 },
            "gemini-weekly": { "remaining_fraction": 0.90, "reset_in_seconds": 560580 },
            "3p-5h": { "remaining_fraction": 0.20, "reset_in_seconds": 3600 },
            "3p-weekly": { "remaining_fraction": 0.50, "reset_in_seconds": 400000 }
        });
        let check = |payload: Value, settings: Option<&str>, five: f64, seven: f64| {
            let settings = settings.map(str::to_owned);
            let out = normalize_with(&payload, now, move || settings).unwrap();
            assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], five);
            assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], seven);
        };

        check(
            json!({
                "model": "Orchestrator (Neon)",
                "orchestrator": { "planner": "Claude Opus 5.5 (High)", "executor": "Claude Sonnet 5.5 (High)" },
                "quota": base_quota
            }),
            None, 80.0, 50.0,
        );
        check(
            json!({
                "model": { "id": "Orchestrator (Neon)", "display_name": "Orchestrator (Neon)" },
                "quota": base_quota
            }),
            Some("claude opus 5.5 (high)"), 80.0, 50.0,
        );
        check(
            json!({
                "model": "Orchestrator (Neon)",
                "orchestrator": { "planner": "Gemini 4 Neon (High)" },
                "quota": base_quota
            }),
            Some("claude opus 5.5 (high)"), 28.0, 10.0,
        );
        check(
            json!({
                "model": "Orchestrator (Neon)",
                "orchestrator": { "executor": "Claude Sonnet 5.5 (High)" },
                "quota": base_quota
            }),
            None, 80.0, 50.0,
        );
    }

    #[test]
    fn orchestrator_model_is_read_from_settings_json() {
        let dir = std::env::temp_dir().join(format!("sl-quota-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"model":"Orchestrator (Neon)","orchestrator":{"planner":"Claude Opus 5.5 (High)"}}"#,
        )
        .unwrap();
        let mut env = HostEnv::new();
        env.insert("ANTIGRAVITY_CLI_DIR".into(), dir.display().to_string());
        let text = settings_orchestrator(&env).unwrap();
        assert!(text.contains("opus"), "{text}");
        assert_eq!(preferred_prefixes(&text), &["claude", "3p", "gemini"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn model_quota_bucket_selects_direct_bucket_and_sibling_without_settings_fallback() {
        let now = 1_793_350_000.0;
        let quota = json!({
            "gemini-5h": { "remaining_fraction": 0.72, "reset_in_seconds": 8100 },
            "gemini-weekly": { "remaining_fraction": 0.90, "reset_in_seconds": 560580 },
            "3p-5h": { "remaining_fraction": 0.20, "reset_in_seconds": 3600 },
            "3p-weekly": { "remaining_fraction": 0.50, "reset_in_seconds": 400000 },
            "claude-5h": { "remaining_fraction": 0.40, "reset_in_seconds": 1800 },
            "claude-weekly": { "remaining_fraction": 0.65, "reset_in_seconds": 300000 },
            "solo-5h": { "remaining_fraction": 0.30, "reset_in_seconds": 1200 },
            "off-5h": { "remaining_fraction": 0.10, "disabled": true }
        });

        // 1. Unknown model / Orchestrator with explicit quota_bucket -> picks 3p directly, never calls settings()
        let out = normalize_with(
            &json!({
                "model": { "id": "Orchestrator (Neon)", "quota_bucket": "3p-5h" },
                "quota": quota
            }),
            now,
            || panic!("settings() should not be called when model.quota_bucket resolves"),
        )
        .unwrap();
        assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], 80.0);
        assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], 50.0);

        // 2. Weekly bucket as primary -> populates seven_day and pairs five_hour from same family
        let out = normalize_with(
            &json!({
                "model": { "id": "FutureModel", "quota_bucket": "claude-weekly" },
                "quota": quota
            }),
            now,
            || None,
        )
        .unwrap();
        assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], 60.0);
        assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], 35.0);

        // 3. Bucket without a sibling does not pull in another family's weekly bucket
        let out = normalize_with(
            &json!({
                "model": { "id": "SoloModel", "quota_bucket": "solo-5h" },
                "quota": quota
            }),
            now,
            || None,
        )
        .unwrap();
        assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], 70.0);
        assert!(out["rate_limits"].get("seven_day").is_none());

        // 4. Disabled or missing quota_bucket falls back cleanly to model-name heuristics
        let out = normalize_with(
            &json!({
                "model": { "id": "Gemini 4 Neon", "quota_bucket": "off-5h" },
                "quota": quota
            }),
            now,
            || None,
        )
        .unwrap();
        assert_eq!(out["rate_limits"]["five_hour"]["used_percentage"], 28.0);
        assert_eq!(out["rate_limits"]["seven_day"]["used_percentage"], 10.0);

        // 5. Mixed separator suffixes (_five-hour / _seven-day) and case-insensitive collision determinism
        let out_a = normalize_with(
            &json!({
                "model": { "id": "Any", "quota_bucket": "Mixed_Five-Hour" },
                "quota": {
                    "mixed_five-hour": { "remaining_fraction": 0.1, "disabled": true },
                    "MIXED_FIVE-HOUR": { "remaining_fraction": 0.75, "reset_in_seconds": 1000 },
                    "mixed_seven-day": { "remaining_fraction": 0.85, "reset_in_seconds": 300000 }
                }
            }),
            now,
            || None,
        )
        .unwrap();
        let out_b = normalize_with(
            &json!({
                "model": { "id": "Any", "quota_bucket": "Mixed_Five-Hour" },
                "quota": {
                    "mixed_seven-day": { "remaining_fraction": 0.85, "reset_in_seconds": 300000 },
                    "MIXED_FIVE-HOUR": { "remaining_fraction": 0.75, "reset_in_seconds": 1000 },
                    "mixed_five-hour": { "remaining_fraction": 0.1, "disabled": true }
                }
            }),
            now,
            || None,
        )
        .unwrap();
        assert_eq!(out_a["rate_limits"], out_b["rate_limits"]);
        assert_eq!(out_a["rate_limits"]["five_hour"]["used_percentage"], 25.0);
        assert_eq!(out_a["rate_limits"]["seven_day"]["used_percentage"], 15.0);
    }
}
