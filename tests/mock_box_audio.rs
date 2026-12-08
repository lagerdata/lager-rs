//! Contract tests for `audio` nets on `/net/command` (box >= 0.69.0).
//!
//! Shapes are taken from the box source: `_audio` in
//! `box/lager/http_handlers/net_command.py` and the result dicts of
//! `box/lager/automation/audio/service.py`. The box wraps each in
//! `{"success": true, "action": ..., "message": ..., "value": {...}}`.

use httpmock::prelude::*;
use lager::wire::{net_command, Timeout};
use lager::{is_retry_safe, Threshold};
use serde_json::{json, Value};

const NET: &str = "mic1";

fn mock_action<'a>(
    server: &'a MockServer,
    action: &str,
    params: Value,
    value: Value,
) -> httpmock::Mock<'a> {
    server.mock(|when, then| {
        when.method(POST).path("/net/command").json_body(json!({
            "netname": NET, "role": "audio", "action": action, "params": params
        }));
        then.status(200).json_body(json!({
            "success": true, "action": action, "message": "ok", "value": value
        }));
    })
}

fn level_value() -> Value {
    json!({
        "rms_dbfs": -42.13, "peak_dbfs": -30.5, "dominant_hz": 210.0,
        "band_hz": [150.0, 300.0], "band_dbfs": -48.2,
        "duration_s": 1.0, "sample_rate": 48000, "card": "BRIO"
    })
}

#[test]
fn listening_is_retried_and_waiting_is_not() {
    let req = |action: &str| net_command(NET, "audio", action, json!({}), Timeout::Default);
    for action in ["level", "noise-floor", "detect", "record"] {
        assert!(is_retry_safe(&req(action)), "{action}");
    }
    for action in ["wait-for-sound", "wait-for-silence"] {
        assert!(!is_retry_safe(&req(action)), "{action}");
    }
}

#[cfg(feature = "blocking")]
mod blocking {
    use super::*;
    use lager::{Error, LagerBox};

    fn client(server: &MockServer) -> LagerBox {
        LagerBox::connect(server.address().to_string()).unwrap()
    }

    #[test]
    fn level_with_a_band() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "level",
            json!({"duration": 1.0, "band": [150.0, 300.0]}),
            level_value(),
        );
        let level = client(&server)
            .audio(NET)
            .level(1.0, Some((150.0, 300.0)))
            .unwrap();
        m.assert();
        assert_eq!(level.rms_dbfs, -42.13);
        assert_eq!(level.peak_dbfs, -30.5);
        assert_eq!(level.dominant_hz, Some(210.0));
        assert_eq!(level.band_hz, Some((150.0, 300.0)));
        assert_eq!(level.band_dbfs, Some(-48.2));
        assert_eq!(level.sample_rate, 48000);
        assert_eq!(level.card, "BRIO");
    }

    #[test]
    fn level_without_a_band_sends_none_and_reads_none() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "level",
            json!({"duration": 2.5}),
            json!({
                "rms_dbfs": -120.0, "peak_dbfs": -120.0, "dominant_hz": null,
                "duration_s": 2.5, "sample_rate": 48000, "card": "BRIO"
            }),
        );
        let level = client(&server).audio(NET).level(2.5, None).unwrap();
        m.assert();
        assert_eq!(level.rms_dbfs, -120.0);
        assert_eq!(level.dominant_hz, None);
        assert_eq!(level.band_hz, None);
        assert_eq!(level.band_dbfs, None);
    }

    #[test]
    fn noise_floor_returns_the_level_and_the_report_has_the_rest() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "noise-floor",
            json!({"duration": 1.0, "band": [150.0, 300.0]}),
            json!({"level_dbfs": -71.4, "band_hz": [150.0, 300.0], "duration_s": 1.0, "card": "BRIO"}),
        );
        let lager = client(&server);
        let mic = lager.audio(NET);
        assert_eq!(mic.noise_floor(1.0, Some((150.0, 300.0))).unwrap(), -71.4);
        let report = mic.noise_floor_report(1.0, Some((150.0, 300.0))).unwrap();
        assert_eq!(report.band_hz, Some((150.0, 300.0)));
        assert_eq!(report.card, "BRIO");
        m.assert_hits(2);
    }

    #[test]
    fn detect_over_a_baseline() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "detect",
            json!({"duration": 1.0, "band": [150.0, 300.0], "baseline_dbfs": -71.4, "margin_db": 6.0}),
            json!({
                "present": true, "level_dbfs": -48.2, "threshold_dbfs": -65.4,
                "band_hz": [150.0, 300.0], "dominant_hz": 210.0, "duration_s": 1.0, "card": "BRIO"
            }),
        );
        let lager = client(&server);
        let mic = lager.audio(NET);
        let threshold = Threshold::over_baseline_by(-71.4, 6.0);
        let found = mic.detect(1.0, Some((150.0, 300.0)), threshold).unwrap();
        assert!(found.present);
        assert_eq!(found.threshold_dbfs, -65.4);
        assert!(mic
            .is_sound_present(1.0, Some((150.0, 300.0)), threshold)
            .unwrap());
        m.assert_hits(2);
    }

    #[test]
    fn detect_with_an_absolute_threshold_and_no_sound() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "detect",
            json!({"duration": 0.5, "threshold_dbfs": -40.0}),
            json!({
                "present": false, "level_dbfs": -80.0, "threshold_dbfs": -40.0,
                "band_hz": null, "dominant_hz": null, "duration_s": 0.5, "card": "BRIO"
            }),
        );
        let present = client(&server)
            .audio(NET)
            .is_sound_present(0.5, None, Threshold::absolute(-40.0))
            .unwrap();
        m.assert();
        assert!(!present);
    }

    #[test]
    fn wait_for_sound_returns_the_time_it_took() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "wait-for-sound",
            json!({"timeout": 5.0, "baseline_dbfs": -70.0}),
            json!({"met": true, "after_s": 1.25, "level_dbfs": -50.0, "threshold_dbfs": -60.0, "card": "BRIO"}),
        );
        let after = client(&server)
            .audio(NET)
            .wait_for_sound(5.0, None, Threshold::over_baseline(-70.0))
            .unwrap();
        m.assert();
        assert_eq!(after, Some(1.25));
    }

    #[test]
    fn wait_for_silence_that_times_out_is_none_with_a_report() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "wait-for-silence",
            json!({"timeout": 2.0, "threshold_dbfs": -60.0}),
            json!({
                "met": false, "after_s": null, "level_dbfs": -45.0,
                "threshold_dbfs": -60.0, "waited_s": 2.31, "card": "BRIO"
            }),
        );
        let lager = client(&server);
        let mic = lager.audio(NET);
        let quiet = Threshold::absolute(-60.0);
        assert_eq!(mic.wait_for_silence(2.0, None, quiet).unwrap(), None);
        let report = mic.wait_for_silence_report(2.0, None, quiet).unwrap();
        assert!(!report.met);
        assert_eq!(report.after_s, None);
        assert_eq!(report.level_dbfs, Some(-45.0));
        assert_eq!(report.waited_s, Some(2.31));
        m.assert_hits(2);
    }

    #[test]
    fn record_decodes_the_wav() {
        let server = MockServer::start();
        let m = mock_action(
            &server,
            "record",
            json!({"duration": 3.0}),
            json!({
                // "RIFF" + 4 bytes
                "wav_base64": "UklGRgECAwQ=", "bytes": 8,
                "duration_s": 3.0, "sample_rate": 48000, "card": "BRIO"
            }),
        );
        let rec = client(&server).audio(NET).record(3.0).unwrap();
        m.assert();
        assert_eq!(rec.wav, b"RIFF\x01\x02\x03\x04");
        assert_eq!(rec.duration_s, 3.0);
        assert_eq!(rec.sample_rate, 48000);
    }

    #[test]
    fn record_with_bad_base64_is_a_decode_error() {
        let server = MockServer::start();
        mock_action(
            &server,
            "record",
            json!({"duration": 1.0}),
            json!({"wav_base64": "!!not base64!!", "duration_s": 1.0, "sample_rate": 48000, "card": "BRIO"}),
        );
        let err = client(&server).audio(NET).record(1.0).unwrap_err();
        assert!(matches!(err, Error::Decode(_)), "{err:?}");
    }

    #[test]
    fn box_refusals_come_back_as_box_errors() {
        let server = MockServer::start();
        // service._duration, raised as ValueError -> 400.
        server.mock(|when, then| {
            when.method(POST)
                .path("/net/command")
                .body_contains("\"level\"");
            then.status(400).json_body(json!({
                "success": false,
                "error": "duration must be between 0.1 and 60 seconds, got 90"
            }));
        });
        // AudioBackendError (microphone unplugged) -> 502.
        server.mock(|when, then| {
            when.method(POST)
                .path("/net/command")
                .body_contains("\"record\"");
            then.status(502).json_body(json!({
                "success": false,
                "error": "Hardware error: no sound card for the audio net"
            }));
        });
        // _resolve_role on a box without the net (or older than 0.69.0).
        server.mock(|when, then| {
            when.method(POST)
                .path("/net/command")
                .body_contains("\"noise-floor\"");
            then.status(404).json_body(json!({
                "success": false, "error": "Net 'mic1 (role audio)' not found"
            }));
        });
        let lager = client(&server);
        let mic = lager.audio(NET);
        let status_of = |e: Error| match e {
            Error::Box { status, message } => (status, message),
            other => panic!("{other:?}"),
        };
        let (s, m) = status_of(mic.level(90.0, None).unwrap_err());
        assert_eq!(s, 400);
        assert!(m.contains("between 0.1 and 60"), "{m}");
        let (s, _) = status_of(mic.record(1.0).unwrap_err());
        assert_eq!(s, 502);
        let (s, m) = status_of(mic.noise_floor(1.0, None).unwrap_err());
        assert_eq!(s, 404);
        assert!(m.contains("not found"), "{m}");
    }
}

#[cfg(feature = "async")]
mod async_parity {
    use super::*;
    use lager::AsyncLagerBox;

    fn client(server: &MockServer) -> AsyncLagerBox {
        AsyncLagerBox::connect(server.address().to_string()).unwrap()
    }

    #[tokio::test]
    async fn async_level_detect_and_record() {
        let server = MockServer::start_async().await;
        mock_action(
            &server,
            "level",
            json!({"duration": 1.0, "band": [150.0, 300.0]}),
            level_value(),
        );
        mock_action(
            &server,
            "detect",
            json!({"duration": 1.0, "threshold_dbfs": -50.0}),
            json!({
                "present": true, "level_dbfs": -42.0, "threshold_dbfs": -50.0,
                "band_hz": null, "dominant_hz": 210.0, "duration_s": 1.0, "card": "BRIO"
            }),
        );
        mock_action(
            &server,
            "record",
            json!({"duration": 1.0}),
            json!({"wav_base64": "UklGRg==", "duration_s": 1.0, "sample_rate": 48000, "card": "BRIO"}),
        );
        let lager = client(&server);
        let mic = lager.audio(NET);
        let level = mic.level(1.0, Some((150.0, 300.0))).await.unwrap();
        assert_eq!(level.band_dbfs, Some(-48.2));
        assert!(mic
            .is_sound_present(1.0, None, Threshold::absolute(-50.0))
            .await
            .unwrap());
        assert_eq!(mic.record(1.0).await.unwrap().wav, b"RIFF");
    }

    #[tokio::test]
    async fn async_wait_for_sound_that_times_out() {
        let server = MockServer::start_async().await;
        mock_action(
            &server,
            "wait-for-sound",
            json!({"timeout": 1.0, "threshold_dbfs": -30.0}),
            json!({
                "met": false, "after_s": null, "level_dbfs": null,
                "threshold_dbfs": -30.0, "waited_s": 1.1, "card": "BRIO"
            }),
        );
        let lager = client(&server);
        let after = lager
            .audio(NET)
            .wait_for_sound(1.0, None, Threshold::absolute(-30.0))
            .await
            .unwrap();
        assert_eq!(after, None);
    }
}
