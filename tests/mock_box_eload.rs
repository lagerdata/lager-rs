//! Contract tests for the e-load actions box 0.71.0 added for the GW Instek
//! PEL-3000: `range` and `von` on `POST /net/command`, and the fields a
//! PEL-3000 adds to `state`. Shapes are taken from `_eload` in
//! `box/lager/http_handlers/net_command.py` and the composite methods in
//! `box/lager/power/eload/gwinstek_pel3000.py`.

#![cfg(feature = "blocking")]

use httpmock::prelude::*;
use lager::{CurrentRange, Error, LagerBox};
use serde_json::{json, Value};

fn client(server: &MockServer) -> LagerBox {
    LagerBox::connect(server.address().to_string()).unwrap()
}

fn request(action: &str, params: Value) -> Value {
    json!({"netname": "load1", "role": "eload", "action": action, "params": params})
}

fn ok(action: &str, message: &str, value: Value) -> Value {
    json!({"success": true, "action": action, "message": message, "value": value})
}

fn assert_unsupported(err: Error, action: &str) {
    match err {
        Error::UnsupportedByBox { message } => {
            assert!(message.contains(&format!("'{action}'")), "{message}");
            assert!(message.contains(">= 0.71.0"), "{message}");
        }
        other => panic!("expected UnsupportedByBox for {action}, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// range
// ---------------------------------------------------------------------------

#[test]
fn current_range_reads_with_no_params() {
    let server = MockServer::start();
    let m = server.mock(|when, then| {
        when.method(POST)
            .path("/net/command")
            .json_body(request("range", json!({})));
        then.status(200).json_body(ok(
            "range",
            "Current range HIGH, CC setting 2.5 A",
            json!({"current_range": "HIGH", "current_setting": 2.5}),
        ));
    });
    let range = client(&server).eload("load1").current_range().unwrap();
    m.assert();
    assert_eq!(range.current_range.as_deref(), Some("HIGH"));
    assert_eq!(range.current_setting, Some(2.5));
}

#[test]
fn set_current_range_sends_the_upper_case_name_and_returns_the_readback() {
    let server = MockServer::start();
    let mut mocks = Vec::new();
    for (range, wire) in [
        (CurrentRange::Low, "LOW"),
        (CurrentRange::High, "HIGH"),
        (CurrentRange::Mid, "MID"),
    ] {
        mocks.push(server.mock(|when, then| {
            when.method(POST)
                .path("/net/command")
                .json_body(request("range", json!({"value": wire})));
            then.status(200).json_body(ok(
                "range",
                "Current range ..., CC setting 0.1 A",
                json!({"current_range": wire, "current_setting": "0.1"}),
            ));
        }));
        let got = client(&server)
            .eload("load1")
            .set_current_range(range)
            .unwrap();
        assert_eq!(got.current_range.as_deref(), Some(wire));
        // A numeric string is accepted, as for every other e-load reading.
        assert_eq!(got.current_setting, Some(0.1));
    }
    for m in mocks {
        m.assert();
    }
}

#[test]
fn set_current_range_with_the_input_on_is_the_box_refusal() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/net/command");
        then.status(502).json_body(json!({
            "success": false,
            "error": "Hardware error: Turn the load input off before changing the current \
                      range: each range keeps its own setpoint."
        }));
    });
    let err = client(&server)
        .eload("load1")
        .set_current_range(CurrentRange::Low)
        .unwrap_err();
    match err {
        Error::Box { status, message } => {
            assert_eq!(status, 502);
            assert!(message.contains("Turn the load input off"), "{message}");
        }
        other => panic!("expected Box, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// von
// ---------------------------------------------------------------------------

#[test]
fn von_reads_with_no_params() {
    let server = MockServer::start();
    let m = server.mock(|when, then| {
        when.method(POST)
            .path("/net/command")
            .json_body(request("von", json!({})));
        then.status(200).json_body(ok(
            "von",
            "Von 0.0 V, latch off",
            json!({"von": 0.0, "von_latch": false}),
        ));
    });
    let von = client(&server).eload("load1").von().unwrap();
    m.assert();
    assert_eq!(von.von, Some(0.0));
    assert_eq!(von.von_latch, Some(false));
}

#[test]
fn set_von_sends_the_value_only() {
    let server = MockServer::start();
    let m = server.mock(|when, then| {
        when.method(POST)
            .path("/net/command")
            .json_body(request("von", json!({"value": 2.5})));
        then.status(200).json_body(ok(
            "von",
            "Von 2.5 V, latch on",
            json!({"von": 2.5, "von_latch": true}),
        ));
    });
    let von = client(&server).eload("load1").set_von(2.5).unwrap();
    m.assert();
    assert_eq!(von.von, Some(2.5));
    assert_eq!(von.von_latch, Some(true));
}

#[test]
fn set_von_latch_sends_a_json_bool() {
    // The box runs `bool(latch)`, so the string "false" would turn it on.
    let server = MockServer::start();
    let mut mocks = Vec::new();
    for latch in [true, false] {
        mocks.push(server.mock(|when, then| {
            when.method(POST)
                .path("/net/command")
                .json_body(request("von", json!({"latch": latch})));
            then.status(200).json_body(ok(
                "von",
                "Von 1.0 V",
                json!({"von": 1.0, "von_latch": latch}),
            ));
        }));
        let von = client(&server).eload("load1").set_von_latch(latch).unwrap();
        assert_eq!(von.von_latch, Some(latch));
    }
    for m in mocks {
        m.assert();
    }
}

#[test]
fn von_latch_the_load_did_not_name_is_none() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/net/command");
        then.status(200).json_body(ok(
            "von",
            "Von 1.0 V, latch unknown",
            json!({"von": 1.0, "von_latch": null}),
        ));
    });
    let von = client(&server).eload("load1").von().unwrap();
    assert_eq!(von.von_latch, None);
}

#[test]
fn set_von_refuses_a_value_the_box_would_misread_before_any_request() {
    let server = MockServer::start();
    let m = server.mock(|when, then| {
        when.method(POST).path("/net/command");
        then.status(200).json_body(ok("von", "", json!({})));
    });
    let lager = client(&server);
    for bad in [-1.0, f64::NAN, f64::INFINITY] {
        let err = lager.eload("load1").set_von(bad).unwrap_err();
        assert!(matches!(err, Error::InvalidArgument(_)), "{bad}: {err:?}");
    }
    m.assert_hits(0);
}

// ---------------------------------------------------------------------------
// Older boxes and other loads
// ---------------------------------------------------------------------------

#[test]
fn range_and_von_on_an_older_box_are_unsupported() {
    for action in ["range", "von"] {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/net/command");
            then.status(400).json_body(json!({
                "success": false, "error": format!("Unknown action '{action}' for eload")
            }));
        });
        let lager = client(&server);
        let load = lager.eload("load1");
        let errs = if action == "range" {
            vec![
                load.current_range().unwrap_err(),
                load.set_current_range(CurrentRange::Low).unwrap_err(),
            ]
        } else {
            vec![
                load.von().unwrap_err(),
                load.set_von(1.0).unwrap_err(),
                load.set_von_latch(true).unwrap_err(),
            ]
        };
        for err in errs {
            assert_unsupported(err, action);
        }
    }
}

#[test]
fn a_load_that_is_not_a_pel3000_is_refused_by_the_box() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/net/command");
        then.status(502).json_body(json!({
            "success": false,
            "error": "Hardware error: E-load 'load1' does not support setting Von."
        }));
    });
    let err = client(&server).eload("load1").von().unwrap_err();
    match err {
        Error::Box { status, message } => {
            assert_eq!(status, 502);
            assert!(
                message.contains("does not support setting Von"),
                "{message}"
            );
        }
        other => panic!("expected Box, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// state
// ---------------------------------------------------------------------------

#[test]
fn state_from_a_pel3000_has_von_range_and_protection() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST)
            .path("/net/command")
            .json_body(request("state", json!({})));
        then.status(200).json_body(ok(
            "state",
            "Mode CC, Enabled, V 5.000, I 0.500, P 2.500",
            json!({
                "mode": "CC", "input_enabled": true,
                "measured_voltage": 5.0, "measured_current": 0.5, "measured_power": 2.5,
                "von": 1.2, "von_latch": true, "current_range": "LOW",
                "protection": ["OV"], "current_setting": 0.5
            }),
        ));
    });
    let st = client(&server).eload("load1").state().unwrap();
    assert_eq!(st.von, Some(1.2));
    assert_eq!(st.von_latch, Some(true));
    assert_eq!(st.current_range.as_deref(), Some("LOW"));
    assert_eq!(st.protection, Some(vec!["OV".to_string()]));
    assert_eq!(st.current_setting, Some(0.5));
    assert!(st.extra.is_empty(), "{:?}", st.extra);
}

#[test]
fn state_from_another_load_leaves_the_pel3000_fields_unset() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/net/command");
        then.status(200).json_body(ok(
            "state",
            "Mode CC, Disabled, V 0.000, I 0.000, P 0.000",
            json!({
                "mode": "CC", "input_enabled": false,
                "measured_voltage": 0.0, "measured_current": 0.0, "measured_power": 0.0,
                "current_setting": 0.1
            }),
        ));
    });
    let st = client(&server).eload("load1").state().unwrap();
    assert_eq!(st.von, None);
    assert_eq!(st.von_latch, None);
    assert_eq!(st.current_range, None);
    assert_eq!(st.protection, None);
}

// ---------------------------------------------------------------------------
// Async twins: the same requests, and the same old-box mapping
// ---------------------------------------------------------------------------

#[cfg(feature = "async")]
mod async_parity {
    use super::*;
    use lager::AsyncLagerBox;

    #[tokio::test]
    async fn async_range_and_von_send_identical_requests() {
        let server = MockServer::start_async().await;
        let range = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/net/command")
                    .json_body(request("range", json!({"value": "LOW"})));
                then.status(200).json_body(ok(
                    "range",
                    "",
                    json!({"current_range": "LOW", "current_setting": 0.1}),
                ));
            })
            .await;
        let von = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/net/command")
                    .json_body(request("von", json!({"value": 1.5})));
                then.status(200)
                    .json_body(ok("von", "", json!({"von": 1.5, "von_latch": false})));
            })
            .await;
        let latch = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/net/command")
                    .json_body(request("von", json!({"latch": true})));
                then.status(200)
                    .json_body(ok("von", "", json!({"von": 1.5, "von_latch": true})));
            })
            .await;
        let lager = AsyncLagerBox::connect(server.address().to_string()).unwrap();
        let load = lager.eload("load1");
        let r = load.set_current_range(CurrentRange::Low).await.unwrap();
        assert_eq!(r.current_range.as_deref(), Some("LOW"));
        assert_eq!(load.set_von(1.5).await.unwrap().von, Some(1.5));
        assert_eq!(
            load.set_von_latch(true).await.unwrap().von_latch,
            Some(true)
        );
        assert!(matches!(
            load.set_von(f64::NAN).await.unwrap_err(),
            Error::InvalidArgument(_)
        ));
        range.assert_async().await;
        von.assert_async().await;
        latch.assert_async().await;
    }

    #[tokio::test]
    async fn async_von_on_an_older_box_is_unsupported() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(POST).path("/net/command");
                then.status(400).json_body(json!({
                    "success": false, "error": "Unknown action 'von' for eload"
                }));
            })
            .await;
        let lager = AsyncLagerBox::connect(server.address().to_string()).unwrap();
        assert_unsupported(lager.eload("load1").von().await.unwrap_err(), "von");
        assert_unsupported(lager.eload("load1").set_von(1.0).await.unwrap_err(), "von");
    }
}
