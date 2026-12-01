use std::collections::VecDeque;

use camera_sim::StateOverlay;
use serde::Serialize;

const CAPACITY: usize = 64;

#[derive(Serialize)]
struct Entry {
    cursor: u64,
    overlay: StateOverlay,
}

pub(crate) struct OverlayHistory {
    generation: String,
    cursor: u64,
    entries: VecDeque<Entry>,
}

impl Default for OverlayHistory {
    fn default() -> Self {
        Self {
            // The configured instance name can be reused across service restarts.
            generation: uuid::Uuid::new_v4().to_string(),
            cursor: 0,
            entries: VecDeque::new(),
        }
    }
}

impl OverlayHistory {
    pub(crate) fn record(&mut self, overlay: StateOverlay) {
        self.cursor += 1;
        if self.entries.len() == CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry {
            cursor: self.cursor,
            overlay,
        });
    }

    pub(crate) fn export(
        &self,
        profile: &str,
        connection: &str,
        after: Option<u64>,
    ) -> Result<String, String> {
        let after = after.unwrap_or(self.cursor);
        let first_bookmark = self.cursor - self.entries.len() as u64;
        if !(first_bookmark..=self.cursor).contains(&after) {
            return Err(format!(
                "overlay cursor {after} is outside the retained range {first_bookmark}..={}",
                self.cursor
            ));
        }
        #[derive(Serialize)]
        struct Export<'a> {
            generation: &'a str,
            profile: &'a str,
            connection: &'a str,
            cursor: u64,
            entries: Vec<&'a Entry>,
        }

        let export = Export {
            generation: &self.generation,
            profile,
            connection,
            cursor: self.cursor,
            entries: self
                .entries
                .iter()
                .skip((after - first_bookmark) as usize)
                .collect(),
        };
        Ok(serde_json::to_string(&export).expect("state overlays contain JSON values"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_bookmarks_fail_without_returning_a_partial_range() {
        let mut history = OverlayHistory::default();
        for _ in 0..=CAPACITY {
            history.record(StateOverlay::default());
        }
        assert!(history.export("camera", "app", Some(0)).is_err());
        let export = history.export("camera", "app", Some(1)).unwrap();
        let export: serde_json::Value = serde_json::from_str(&export).unwrap();
        assert_eq!(export["entries"].as_array().unwrap().len(), CAPACITY);
        assert_eq!(export["entries"][0]["cursor"], 2);
        assert_eq!(export["cursor"], CAPACITY + 1);
    }
}
