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

#[cfg(test)]
mod replay_tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use camera_sim::Engine;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::Mutex;

    use crate::{Config, Server};

    const REPLAY_MANIFEST: &str = r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Replay Camera, firmware: "1" }
connections:
  app:
    kind: ptpip-app
    initShape: app82
    liveViewDelivery: { kind: stream }
    commandFraming: compressed
    eventFraming: usb
    bindings: { command: 15740, event: 15741, liveView: 15742 }
operations:
  "0x1002": { name: OpenSession, connections: [app] }
properties: {}
"#;

    async fn start_replay_server(
        root: &std::path::Path,
        instance_id: &str,
    ) -> (
        SocketAddr,
        Arc<Mutex<Engine>>,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let server = Server::bind(Config {
            instance_id: instance_id.into(),
            profile: "test/replay".into(),
            connection: "app".into(),
            manifest_yaml: REPLAY_MANIFEST.into(),
            media_root: root.to_path_buf(),
            command_bind: Some("127.0.0.1:0".parse().unwrap()),
            liveview_bind: Some("127.0.0.1:0".parse().unwrap()),
            event_bind: Some("127.0.0.1:0".parse().unwrap()),
            knock_bind: None,
            pcss_init_fails: 0,
            pcss_shutter_enqueue_count: 0,
            control_bind: "127.0.0.1:0".parse().unwrap(),
            liveview_dir: None,
            state_callback: None,
        })
        .await
        .unwrap();
        let control = server.control_addr();
        let engine = Arc::clone(&server.engine);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run(stop_rx));
        (control, engine, stop_tx, task)
    }

    async fn http_json(
        addr: SocketAddr,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (u16, serde_json::Value) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let request = match body {
            Some(payload) => format!(
                "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            ),
            None => format!("{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"),
        };
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        let (headers, body) = response
            .split_once("\r\n\r\n")
            .expect("HTTP response should separate headers and body");
        let status: u16 = headers
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .expect("HTTP response should include a numeric status code");
        (status, serde_json::from_str(body).unwrap())
    }

    #[tokio::test]
    async fn replay_ap_and_aux_overlays_mutates_fresh_engine_state() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let (source_control, source_engine, stop_source, source_task) =
            start_replay_server(source_dir.path(), "overlay-source").await;
        let (target_control, target_engine, stop_target, target_task) =
            start_replay_server(target_dir.path(), "overlay-target").await;

        {
            let mut engine = target_engine.lock().await;
            assert!(!engine.ap_refusal_active());
            assert_eq!(engine.ap_should_refuse(), None);
            assert_eq!(engine.aux_budget(), None);
            assert_eq!(engine.aux_available(), None);
        }

        // Step 1: arm one-shot AP refusal latch and set a bounded aux descriptor budget.
        let (status, reply) = http_json(
            source_control,
            "PATCH",
            "/state",
            Some(r#"{"ap_act_short_latch":true,"aux_descriptor_budget":2}"#),
        )
        .await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["applied"]["ap_act_short_latch"], true);
        assert_eq!(reply["applied"]["ap_held_term"], false);
        assert_eq!(reply["applied"]["aux_descriptor_budget"], true);
        assert_eq!(reply["applied"]["aux_reset"], false);
        {
            let mut engine = source_engine.lock().await;
            assert!(engine.ap_refusal_active());
            assert_eq!(engine.aux_budget(), Some(2));
            assert_eq!(engine.aux_available(), Some(2));
            engine.aux_orphan_leak().unwrap();
            engine.aux_managed_open().unwrap();
            assert_eq!(engine.aux_available(), Some(0));
            assert_eq!(engine.aux_orphan_leak().unwrap_err(), "EMFILE");
        }

        // Step 2: set held AP refusal term and reset exhausted aux descriptors.
        let (status, reply) = http_json(
            source_control,
            "PATCH",
            "/state",
            Some(r#"{"ap_held_term":true,"aux_reset":true}"#),
        )
        .await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["applied"]["ap_act_short_latch"], false);
        assert_eq!(reply["applied"]["ap_held_term"], true);
        assert_eq!(reply["applied"]["aux_descriptor_budget"], false);
        assert_eq!(reply["applied"]["aux_reset"], true);
        {
            let engine = source_engine.lock().await;
            assert!(engine.ap_refusal_active());
            assert_eq!(engine.aux_budget(), Some(2));
            assert_eq!(engine.aux_available(), Some(2));
        }

        // Step 3: clear AP refusal fields, shrink aux budget, and keep aux_reset false.
        let (status, reply) = http_json(
            source_control,
            "PATCH",
            "/state",
            Some(
                r#"{"ap_act_short_latch":false,"ap_held_term":false,"aux_descriptor_budget":1,"aux_reset":false}"#,
            ),
        )
        .await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["applied"]["ap_act_short_latch"], true);
        assert_eq!(reply["applied"]["ap_held_term"], true);
        assert_eq!(reply["applied"]["aux_descriptor_budget"], true);
        assert_eq!(reply["applied"]["aux_reset"], true);
        {
            let engine = source_engine.lock().await;
            assert!(!engine.ap_refusal_active());
            assert_eq!(engine.aux_budget(), Some(1));
            assert_eq!(engine.aux_available(), Some(1));
        }

        let (status, export) =
            http_json(source_control, "GET", "/state-overlays?after=0", None).await;
        assert_eq!(status, 200, "{export}");
        assert_eq!(export["cursor"], 3);
        let entries = export["entries"].as_array().unwrap();
        assert_eq!(
            export["entries"],
            serde_json::json!([
                {
                    "cursor": 1,
                    "overlay": {
                        "ap_act_short_latch": true,
                        "aux_descriptor_budget": 2
                    }
                },
                {
                    "cursor": 2,
                    "overlay": {
                        "ap_held_term": true,
                        "aux_reset": true
                    }
                },
                {
                    "cursor": 3,
                    "overlay": {
                        "ap_act_short_latch": false,
                        "ap_held_term": false,
                        "aux_descriptor_budget": 1,
                        "aux_reset": false
                    }
                }
            ])
        );

        // Replay step 1 on the fresh target server and verify engine behavior.
        let step1 = entries[0]["overlay"].to_string();
        let (status, reply) = http_json(target_control, "PATCH", "/state", Some(&step1)).await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["applied"]["ap_act_short_latch"], true);
        assert_eq!(reply["applied"]["aux_descriptor_budget"], true);
        {
            let mut engine = target_engine.lock().await;
            assert!(engine.ap_refusal_active());
            assert_eq!(engine.ap_should_refuse(), Some((0x0080, 2)));
            assert_eq!(engine.ap_should_refuse(), None);
            assert!(!engine.ap_refusal_active());
            assert_eq!(engine.aux_budget(), Some(2));
            assert_eq!(engine.aux_available(), Some(2));
            engine.aux_orphan_leak().unwrap();
            engine.aux_managed_open().unwrap();
            assert_eq!(engine.aux_available(), Some(0));
            assert_eq!(engine.aux_orphan_leak().unwrap_err(), "EMFILE");
        }

        // Replay step 2 on the fresh target server and verify held refusal and aux reset.
        let step2 = entries[1]["overlay"].to_string();
        let (status, reply) = http_json(target_control, "PATCH", "/state", Some(&step2)).await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["applied"]["ap_held_term"], true);
        assert_eq!(reply["applied"]["aux_reset"], true);
        {
            let mut engine = target_engine.lock().await;
            assert!(engine.ap_refusal_active());
            assert_eq!(engine.ap_should_refuse(), Some((0x0080, 2)));
            assert_eq!(engine.ap_should_refuse(), Some((0x0080, 2)));
            assert!(engine.ap_refusal_active());
            assert_eq!(engine.aux_budget(), Some(2));
            assert_eq!(engine.aux_available(), Some(2));
            engine.aux_orphan_leak().unwrap();
            engine.aux_orphan_leak().unwrap();
            assert_eq!(engine.aux_available(), Some(0));
        }

        // Replay step 3 on the fresh target server and verify cleared refusal and clamped budget.
        let step3 = entries[2]["overlay"].to_string();
        let (status, reply) = http_json(target_control, "PATCH", "/state", Some(&step3)).await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["applied"]["ap_act_short_latch"], true);
        assert_eq!(reply["applied"]["ap_held_term"], true);
        assert_eq!(reply["applied"]["aux_descriptor_budget"], true);
        assert_eq!(reply["applied"]["aux_reset"], true);
        {
            let mut engine = target_engine.lock().await;
            assert!(!engine.ap_refusal_active());
            assert_eq!(engine.ap_should_refuse(), None);
            assert_eq!(engine.aux_budget(), Some(1));
            assert_eq!(engine.aux_available(), Some(0));
        }

        stop_source.send(()).unwrap();
        stop_target.send(()).unwrap();
        source_task.await.unwrap();
        target_task.await.unwrap();
    }
}
