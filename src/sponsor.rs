//! SponsorBlock: parts of a video its users marked as sponsor reads,
//! self-promotion or "like and subscribe" reminders, skipped while playing.
//!
//! The lookup sends only the first 4 hex digits of the video id's SHA-256
//! and picks the video out of the answer, so the server never learns which
//! video is playing.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;

/// Kinds skipped: paid sponsor reads, the creator's own promotion, and
/// reminders to like, subscribe or follow.
pub const CATEGORIES: [&str; 3] = ["sponsor", "selfpromo", "interaction"];

#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub category: String,
    /// Already skipped once: seeking back into it plays it.
    pub done: bool,
}

/// The segments to skip in video `id`, in order; none when nobody marked any.
pub fn fetch(id: &str) -> Result<Vec<Segment>, String> {
    let hash = Sha256::digest(id.as_bytes());
    let prefix: String = hash[..2].iter().map(|b| format!("{b:02x}")).collect();
    let cats = format!("[{}]", CATEGORIES.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(","));
    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_global(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut response = agent
        .get(&format!("https://sponsor.ajay.app/api/skipSegments/{prefix}"))
        .query("categories", &cats)
        .call()
        .map_err(|e| format!("SponsorBlock: {e}"))?;
    match response.status().as_u16() {
        // no video with this prefix has segments
        404 => return Ok(Vec::new()),
        200 => {}
        s => return Err(format!("SponsorBlock answered HTTP {s}")),
    }
    let body = response.body_mut().read_to_vec().map_err(|e| format!("SponsorBlock: {e}"))?;
    let v: Value = serde_json::from_slice(&body).map_err(|_| "SponsorBlock sent bad JSON".to_string())?;
    Ok(parse(&v, id))
}

fn parse(v: &Value, id: &str) -> Vec<Segment> {
    let Some(video) = v.as_array().and_then(|a| a.iter().find(|x| x["videoID"] == id)) else {
        return Vec::new();
    };
    let mut out: Vec<Segment> = video["segments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["actionType"].as_str().unwrap_or("skip") == "skip")
        .filter_map(|s| {
            let category = s["category"].as_str()?;
            if !CATEGORIES.contains(&category) {
                return None;
            }
            let start = s["segment"][0].as_f64()?;
            let end = s["segment"][1].as_f64()?;
            // under a second is not worth a seek
            (end - start >= 1.0).then(|| Segment { start, end, category: category.to_string(), done: false })
        })
        .collect();
    out.sort_by(|a, b| a.start.total_cmp(&b.start));
    out
}

/// The segment to skip at `clock`, if any: inside one not skipped yet, and
/// not in its last half second (a seek there would gain nothing).
pub fn due(segments: &mut [Segment], clock: f64) -> Option<&mut Segment> {
    segments.iter_mut().find(|s| !s.done && clock >= s.start && clock < s.end - 0.5)
}

/// What the status line calls a category.
pub fn label(category: &str) -> &str {
    match category {
        "sponsor" => "sponsor",
        "selfpromo" => "self-promotion",
        "interaction" => "subscribe reminder",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn picks_this_video_and_skippable_kinds() {
        let v = json!([
            {"videoID": "other", "segments": [{"category": "sponsor", "actionType": "skip", "segment": [1.0, 9.0]}]},
            {"videoID": "abc", "segments": [
                {"category": "selfpromo", "actionType": "skip", "segment": [100.0, 120.5]},
                {"category": "sponsor", "actionType": "skip", "segment": [10.0, 40.0]},
                {"category": "sponsor", "actionType": "mute", "segment": [50.0, 60.0]},
                {"category": "intro", "actionType": "skip", "segment": [0.0, 5.0]},
                {"category": "interaction", "actionType": "skip", "segment": [70.0, 70.4]}
            ]}
        ]);
        let s = parse(&v, "abc");
        assert_eq!(s.iter().map(|s| (s.start, s.category.as_str())).collect::<Vec<_>>(), [(10.0, "sponsor"), (100.0, "selfpromo")]);
        assert!(parse(&v, "nope").is_empty());
    }

    #[test]
    fn skips_once_and_not_at_the_very_end() {
        let mut s = vec![Segment { start: 10.0, end: 40.0, category: "sponsor".into(), done: false }];
        assert!(due(&mut s, 9.9).is_none());
        assert!(due(&mut s, 39.7).is_none());
        due(&mut s, 12.0).unwrap().done = true;
        assert!(due(&mut s, 13.0).is_none());
    }
}
