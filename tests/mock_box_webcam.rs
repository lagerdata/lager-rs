//! Contract tests for the webcam `view`, `record`, snapshot options and
//! detailed `status` on `/net/command` (box >= 0.70.0).
//!
//! Shapes are taken from the box source: `_webcam` in
//! `box/lager/http_handlers/net_command.py`, and `describe_view`,
//! `describe_still` and `record_video` in
//! `box/lager/automation/webcam/controls.py`. The box wraps each in
//! `{"success": true, "action": ..., "message": ..., "value": {...}}`.

use httpmock::prelude::*;
use serde_json::{json, Value};

const NET: &str = "cam1";

/// "\xFF\xD8\xFF\xE0hi\n": a JPEG start-of-image and APP0 marker.
const JPEG_B64: &str = "/9j/4GhpCg==";
const JPEG: [u8; 7] = [0xFF, 0xD8, 0xFF, 0xE0, b'h', b'i', b'\n'];
/// The first 8 bytes of an MP4: a box size and `ftyp`.
const MP4_B64: &str = "AAAAGGZ0eXA=";
const MP4: [u8; 8] = [0, 0, 0, 0x18, b'f', b't', b'y', b'p'];

fn mock_action<'a>(
    server: &'a MockServer,
    action: &str,
    params: Value,
    value: Value,
) -> httpmock::Mock<'a> {
    server.mock(|when, then| {
        when.method(POST).path("/net/command").json_body(json!({
            "netname": NET, "role": "webcam", "action": action, "params": params
        }));
        then.status(200).json_body(json!({
            "success": true, "action": action, "message": "ok", "value": value
        }));
    })
}

/// Any request, answered with the box's error envelope.
fn mock_refusal<'a>(server: &'a MockServer, status: u16, error: &str) -> httpmock::Mock<'a> {
    let error = error.to_string();
    server.mock(move |when, then| {
        when.method(POST).path("/net/command");
        then.status(status)
            .json_body(json!({"success": false, "error": error}));
    })
}

fn view_value(clamped: Value) -> Value {
    json!({
        "zoom": 4.0, "x": 0.875, "y": 0.5, "rotate": 90, "flip_h": true, "flip_v": false,
        "region": {"x1": 0.75, "y1": 0.375, "x2": 1.0, "y2": 0.625},
        "width": 480, "height": 640, "clamped": clamped
    })
}

fn frame_value() -> Value {
    json!({
        "width": 408, "height": 306,
        "region": {"x1": 0.5, "y1": 0.5, "x2": 0.625, "y2": 0.625},
        "source": {"width": 3264, "height": 2448}, "scale": 1.0,
        "grid": true, "raw": false, "seq": 1234, "age": 0.041
    })
}

fn video_value() -> Value {
    json!({
        "width": 640, "height": 480, "fps": 10.0, "frames": 20, "camera_frames": 19,
        "stalled_s": 0.1, "duration_s": 2.0, "truncated": null, "codec": "mp4v"
    })
}

/// What the box says for a stream started before it was updated.
const OLDER_STREAM: &str = "Hardware error: The stream for net 'cam1' was started by an older \
    box version that has no view control \u{2014} stop it and start it again";

#[cfg(feature = "blocking")]
mod blocking {
    use super::*;
    use lager::{
        Error, LagerBox, RecordOptions, Rotation, SnapshotOptions, ViewChange, WebcamRegion,
    };

    fn client(server: &MockServer) -> LagerBox {
        LagerBox::connect(server.address().to_string()).unwrap()
    }

    #[test]
    fn view_reads_with_no_fields() {
        let server = MockServer::start();
        // A read carries no `clamped`.
        let mut value = view_value(json!([]));
        value.as_object_mut().unwrap().remove("clamped");
        let m = mock_action(&server, "view", json!({}), value);
        let view = client(&server).webcam(NET).view().unwrap();
        m.assert();
        assert_eq!(view.zoom, 4.0);
        assert_eq!((view.x, view.y), (0.875, 0.5));
        assert_eq!(view.rotate, 90);
        assert!(view.flip_h && !view.flip_v);
        assert_eq!(
            view.region,
            Some(WebcamRegion::new(0.75, 0.375, 1.0, 0.625))
        );
        assert_eq!((view.width, view.height), (Some(480), Some(640)));
        assert!(view.clamped.is_empty());
    }

    #[test]
    fn set_view_sends_the_change_and_reports_what_was_clamped() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "view",
            json!({"zoom": 9.0, "x": 0.95, "rotate": 90, "flip_h": true}),
            view_value(json!(["zoom", "x"])),
        );
        let view = client(&server)
            .webcam(NET)
            .set_view(&ViewChange {
                zoom: Some(9.0),
                x: Some(0.95),
                rotate: Some(Rotation::Deg90),
                flip_h: Some(true),
                ..ViewChange::default()
            })
            .unwrap();
        m.assert();
        assert_eq!(view.zoom, 4.0);
        assert_eq!(view.clamped, ["zoom", "x"]);
    }

    #[test]
    fn set_view_refuses_locally_without_a_request() {
        let server = MockServer::start();
        let m = mock_action(&server, "view", json!({}), view_value(json!([])));
        let lager = client(&server);
        let cam = lager.webcam(NET);
        let refusals = [
            ViewChange {
                zoom: Some(f64::NAN),
                ..ViewChange::default()
            },
            ViewChange {
                zoom: Some(2.0),
                zoom_by: Some(2.0),
                ..ViewChange::default()
            },
            ViewChange {
                region: Some(WebcamRegion::new(0.5, 0.5, 0.5, 0.9)),
                ..ViewChange::default()
            },
        ];
        for change in refusals {
            match cam.set_view(&change) {
                Err(Error::InvalidArgument(_)) => {}
                other => panic!("expected InvalidArgument for {change:?}, got {other:?}"),
            }
        }
        m.assert_hits(0);
    }

    #[test]
    fn view_and_record_on_an_older_box_are_unsupported() {
        let server = MockServer::start();
        let lager = client(&server);
        let cam = lager.webcam(NET);
        let mut view = mock_refusal(&server, 400, "Unknown action 'view' for webcam");
        match cam.view().unwrap_err() {
            Error::UnsupportedByBox { message } => {
                assert!(
                    message.contains("'view'") && message.contains("0.70.0"),
                    "{message}"
                )
            }
            other => panic!("expected UnsupportedByBox, got {other:?}"),
        }
        view.delete();
        mock_refusal(&server, 400, "Unknown action 'record' for webcam");
        match cam.record(&RecordOptions::new(2.0)).unwrap_err() {
            Error::UnsupportedByBox { message } => {
                assert!(
                    message.contains("'record'") && message.contains("0.70.0"),
                    "{message}"
                )
            }
            other => panic!("expected UnsupportedByBox, got {other:?}"),
        }
    }

    #[test]
    fn an_older_stream_must_be_restarted() {
        let server = MockServer::start();
        mock_refusal(&server, 502, OLDER_STREAM);
        match client(&server).webcam(NET).view().unwrap_err() {
            Error::StreamRestartRequired { message } => {
                assert!(
                    message.starts_with("The stream for net 'cam1'"),
                    "{message}"
                );
                assert!(message.ends_with("stop it and start it again"), "{message}");
            }
            other => panic!("expected StreamRestartRequired, got {other:?}"),
        }
    }

    #[test]
    fn other_box_errors_pass_through() {
        let server = MockServer::start();
        mock_refusal(
            &server,
            502,
            "Hardware error: No active stream for net 'cam1' \u{2014} start it first",
        );
        match client(&server).webcam(NET).view().unwrap_err() {
            Error::Box {
                status: 502,
                message,
            } => assert!(message.contains("start it first")),
            other => panic!("expected Box 502, got {other:?}"),
        }
    }

    #[test]
    fn snapshot_with_options_describes_the_still() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "snapshot",
            json!({"center": [0.5625, 0.5625], "zoom": 8.0, "max_size": 1024,
                   "full_res": true, "grid": true, "fresh": true}),
            json!({"jpeg_base64": JPEG_B64, "bytes": 7, "frame": frame_value()}),
        );
        let snap = client(&server)
            .webcam(NET)
            .snapshot_with(&SnapshotOptions {
                center: Some((0.5625, 0.5625)),
                zoom: Some(8.0),
                max_size: Some(1024),
                full_res: true,
                grid: true,
                fresh: true,
                ..SnapshotOptions::default()
            })
            .unwrap();
        m.assert();
        assert_eq!(snap.jpeg, JPEG);
        let frame = snap.frame.expect("frame");
        assert_eq!((frame.width, frame.height), (Some(408), Some(306)));
        assert_eq!(
            frame.region,
            Some(WebcamRegion::new(0.5, 0.5, 0.625, 0.625))
        );
        let source = frame.source.expect("source");
        assert_eq!((source.width, source.height), (3264, 2448));
        assert!(frame.grid && !frame.raw);
        assert_eq!(frame.seq, Some(1234));
        assert_eq!(frame.age, Some(0.041));
    }

    #[test]
    fn snapshot_with_a_region() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "snapshot",
            json!({"region": [0.25, 0.0, 0.75, 0.5]}),
            json!({"jpeg_base64": JPEG_B64, "bytes": 7, "frame": frame_value()}),
        );
        let snap = client(&server)
            .webcam(NET)
            .snapshot_with(&SnapshotOptions {
                region: Some(WebcamRegion::new(0.25, 0.0, 0.75, 0.5)),
                ..SnapshotOptions::default()
            })
            .unwrap();
        m.assert();
        assert!(snap.frame.is_some());
    }

    #[test]
    fn snapshot_options_on_an_older_box_are_unsupported_not_ignored() {
        // A box older than 0.70.0 ignores the options and sends the stream's
        // picture with no `frame`.
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/net/command");
            then.status(200).json_body(json!({
                "success": true, "action": "snapshot", "message": "Snapshot captured",
                "value": {"jpeg_base64": JPEG_B64, "bytes": 7}
            }));
        });
        let lager = client(&server);
        let cam = lager.webcam(NET);
        let options = SnapshotOptions {
            grid: true,
            ..SnapshotOptions::default()
        };
        match cam.snapshot_with(&options).unwrap_err() {
            Error::UnsupportedByBox { message } => assert!(message.contains("0.70.0"), "{message}"),
            other => panic!("expected UnsupportedByBox, got {other:?}"),
        }
        // With no options the stream's picture is what was asked for.
        let plain = cam.snapshot_with(&SnapshotOptions::default()).unwrap();
        assert_eq!(plain.jpeg, JPEG);
        assert_eq!(plain.frame, None);
        // And `snapshot()` is unchanged.
        assert_eq!(cam.snapshot().unwrap(), JPEG);
    }

    #[test]
    fn snapshot_with_on_a_box_without_snapshot_names_0_47() {
        let server = MockServer::start();
        mock_refusal(&server, 400, "Unknown action 'snapshot' for webcam");
        match client(&server)
            .webcam(NET)
            .snapshot_with(&SnapshotOptions::default())
            .unwrap_err()
        {
            Error::UnsupportedByBox { message } => assert!(message.contains("0.47.0"), "{message}"),
            other => panic!("expected UnsupportedByBox, got {other:?}"),
        }
    }

    #[test]
    fn record_returns_the_video_and_its_description() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "record",
            json!({"duration": 2.0, "fps": 10.0, "max_size": 640}),
            json!({"mp4_base64": MP4_B64, "bytes": 8, "video": video_value()}),
        );
        let rec = client(&server)
            .webcam(NET)
            .record(&RecordOptions {
                duration_s: 2.0,
                fps: Some(10.0),
                max_size: Some(640),
            })
            .unwrap();
        m.assert();
        assert_eq!(rec.mp4, MP4);
        let video = rec.video;
        assert_eq!((video.width, video.height), (Some(640), Some(480)));
        assert_eq!(video.fps, Some(10.0));
        assert_eq!((video.frames, video.camera_frames), (Some(20), Some(19)));
        assert_eq!(video.stalled_s, Some(0.1));
        assert_eq!(video.duration_s, Some(2.0));
        assert_eq!(video.truncated, None);
        assert_eq!(video.codec.as_deref(), Some("mp4v"));
    }

    #[test]
    fn a_recording_cut_short_says_why() {
        let server = MockServer::start();
        let mut video = video_value();
        video["truncated"] = json!("size");
        video["duration_s"] = json!(5.7);
        mock_action(
            &server,
            "record",
            json!({"duration": 12.0}),
            json!({"mp4_base64": MP4_B64, "bytes": 8, "video": video}),
        );
        let rec = client(&server)
            .webcam(NET)
            .record(&RecordOptions::new(12.0))
            .unwrap();
        assert_eq!(rec.video.truncated.as_deref(), Some("size"));
    }

    #[test]
    fn record_refuses_out_of_range_options_without_a_request() {
        let server = MockServer::start();
        let m = mock_action(&server, "record", json!({}), json!({}));
        let lager = client(&server);
        let cam = lager.webcam(NET);
        for options in [
            RecordOptions::new(0.4),
            RecordOptions::new(61.0),
            RecordOptions::new(f64::NAN),
            RecordOptions {
                fps: Some(61.0),
                ..RecordOptions::new(1.0)
            },
            RecordOptions {
                max_size: Some(15),
                ..RecordOptions::new(1.0)
            },
        ] {
            match cam.record(&options) {
                Err(Error::InvalidArgument(_)) => {}
                other => panic!("expected InvalidArgument for {options:?}, got {other:?}"),
            }
        }
        m.assert_hits(0);
    }

    #[test]
    fn status_detail_describes_the_stream() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "status",
            json!({"detail": true}),
            json!({
                "running": true, "url": "http://box:8086/", "port": 8086,
                "video_device": "/dev/video0", "source": "cli", "started_by": null,
                "stream": {
                    "zoom": 1.0, "x": 0.5, "y": 0.5, "rotate": 0, "flip_h": false,
                    "flip_v": false,
                    "region": {"x1": 0.0, "y1": 0.0, "x2": 1.0, "y2": 1.0},
                    "width": 640, "height": 480, "model": "IPEVO V4K PRO", "fps": 29.9,
                    "frame_age": 0.03, "capturing": true, "camera_access": null,
                    "mode": {"width": 640, "height": 480, "fps": 30},
                    "mode_error": null,
                    "modes": [{"width": 3264, "height": 2448, "fps": [15]},
                              {"width": 640, "height": 480, "fps": [30, 15]}],
                    "full_res": {"width": 3264, "height": 2448, "fps": 15}
                }
            }),
        );
        let status = client(&server).webcam(NET).status_detail().unwrap();
        m.assert();
        assert!(status.running);
        let stream = status.stream.expect("stream");
        assert_eq!(stream.model.as_deref(), Some("IPEVO V4K PRO"));
        assert_eq!(stream.fps, Some(29.9));
        assert_eq!(stream.frame_age, Some(0.03));
        assert_eq!(stream.capturing, Some(true));
        assert_eq!(stream.camera_access, None);
        assert_eq!(stream.mode.as_ref().and_then(|m| m.fps), Some(30.0));
        assert_eq!(stream.modes.len(), 2);
        assert_eq!(stream.modes[1].fps, [30.0, 15.0]);
        let full_res = stream.full_res.expect("full_res");
        assert_eq!((full_res.width, full_res.height), (Some(3264), Some(2448)));
        assert_eq!(stream.region, Some(WebcamRegion::full()));
    }

    #[test]
    fn status_detail_without_a_stream_description() {
        // An older box leaves `stream` out; a newer box with an older stream
        // sends null; with no stream running there is nothing to describe.
        for value in [
            json!({"running": true, "url": "http://box:8086/", "port": 8086,
                   "video_device": "/dev/video0"}),
            json!({"running": true, "url": "http://box:8086/", "port": 8086,
                   "video_device": "/dev/video0", "stream": null}),
            json!({"running": false}),
        ] {
            let server = MockServer::start();
            mock_action(&server, "status", json!({"detail": true}), value);
            let status = client(&server).webcam(NET).status_detail().unwrap();
            assert!(status.stream.is_none());
        }
    }

    #[test]
    fn plain_status_is_unchanged() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "status",
            json!({}),
            json!({"running": true, "url": "http://box:8086/", "port": 8086,
                   "video_device": "/dev/video0"}),
        );
        let status = client(&server).webcam(NET).status().unwrap();
        m.assert();
        assert!(status.running && status.stream.is_none());
    }
}

#[cfg(feature = "async")]
mod async_parity {
    use super::*;
    use lager::{AsyncLagerBox, Error, RecordOptions, SnapshotOptions, ViewChange};

    fn client(server: &MockServer) -> AsyncLagerBox {
        AsyncLagerBox::connect(server.address().to_string()).unwrap()
    }

    #[tokio::test]
    async fn async_view_record_snapshot_and_status() {
        let server = MockServer::start_async().await;
        mock_action(&server, "view", json!({}), view_value(json!([])));
        mock_action(
            &server,
            "view",
            json!({"zoom_by": 2.0, "reset": true}),
            view_value(json!(["zoom"])),
        );
        mock_action(
            &server,
            "record",
            json!({"duration": 0.5}),
            json!({"mp4_base64": MP4_B64, "bytes": 8, "video": video_value()}),
        );
        mock_action(
            &server,
            "snapshot",
            json!({"fresh": true}),
            json!({"jpeg_base64": JPEG_B64, "bytes": 7, "frame": frame_value()}),
        );
        mock_action(
            &server,
            "status",
            json!({"detail": true}),
            json!({"running": true, "stream": {"fps": 30.0, "capturing": true}}),
        );
        let lager = client(&server);
        let cam = lager.webcam(NET);
        assert_eq!(cam.view().await.unwrap().zoom, 4.0);
        let changed = cam
            .set_view(&ViewChange {
                zoom_by: Some(2.0),
                reset: true,
                ..ViewChange::default()
            })
            .await
            .unwrap();
        assert_eq!(changed.clamped, ["zoom"]);
        assert_eq!(cam.record(&RecordOptions::new(0.5)).await.unwrap().mp4, MP4);
        let snap = cam
            .snapshot_with(&SnapshotOptions {
                fresh: true,
                ..SnapshotOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(snap.jpeg, JPEG);
        assert!(snap.frame.is_some());
        let status = cam.status_detail().await.unwrap();
        assert_eq!(status.stream.and_then(|s| s.fps), Some(30.0));
    }

    #[tokio::test]
    async fn async_compat_errors() {
        let server = MockServer::start_async().await;
        mock_refusal(&server, 502, OLDER_STREAM);
        let lager = client(&server);
        let cam = lager.webcam(NET);
        match cam.record(&RecordOptions::new(1.0)).await.unwrap_err() {
            Error::StreamRestartRequired { .. } => {}
            other => panic!("expected StreamRestartRequired, got {other:?}"),
        }
        match cam.record(&RecordOptions::new(100.0)).await.unwrap_err() {
            Error::InvalidArgument(message) => {
                assert_eq!(message, "duration must be from 0.5 to 60 seconds")
            }
            other => panic!("expected InvalidArgument, got {other:?}"),
        }
    }
}
