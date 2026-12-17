//! Electronic-load nets (Rigol DL3000 family, GW Instek PEL-3000).
//!
//! Every load takes the mode setpoints, the input switch and the state read.
//! Box software 0.71.0 added two actions that only a PEL-3000 serves: the
//! current range ([`Eload::current_range`] / [`Eload::set_current_range`])
//! and Von with its latch ([`Eload::von`], [`Eload::set_von`],
//! [`Eload::set_von_latch`]). On a box older than 0.71.0 they fail with
//! [`Error::UnsupportedByBox`](crate::Error::UnsupportedByBox); on a 0.71.0
//! box with a load that is not a PEL-3000, the box refuses them with
//! [`Error::Box`](crate::Error::Box) (HTTP 502) naming the setting.

use serde::Deserialize;

use super::net_handle;
use crate::wire::lenient;
pub use crate::wire::EloadState;

/// Box software that serves the `range` and `von` e-load actions.
pub const ELOAD_RANGE_VON_SINCE: &str = ">= 0.71.0";

/// E-load operating mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EloadMode {
    /// Constant current (A).
    Cc,
    /// Constant voltage (V).
    Cv,
    /// Constant resistance (ohm).
    Cr,
    /// Constant power (W).
    Cp,
}

impl EloadMode {
    /// Wire encoding (the `/net/command` action name).
    pub fn as_str(&self) -> &'static str {
        match self {
            EloadMode::Cc => "cc",
            EloadMode::Cv => "cv",
            EloadMode::Cr => "cr",
            EloadMode::Cp => "cp",
        }
    }
}

/// A PEL-3000 current range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurrentRange {
    /// The high range: the load's full current.
    High,
    /// The low range: finer resolution and accuracy at low currents.
    Low,
    /// The middle range, on older PEL-3000 models only. A load without it
    /// refuses the change.
    Mid,
}

impl CurrentRange {
    /// Wire encoding (the `value` of the `range` action).
    pub fn as_str(&self) -> &'static str {
        match self {
            CurrentRange::High => "HIGH",
            CurrentRange::Low => "LOW",
            CurrentRange::Mid => "MID",
        }
    }
}

/// The current range of a PEL-3000 and the constant-current setpoint it
/// holds, as the load reports them. Each range keeps its own CC, CR and CP
/// setpoints, so a range change brings back whatever setpoint that range
/// last had.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct EloadRange {
    /// The range as the load names it (its `:CRANge?` reply, such as
    /// `"HIGH"` or `"LOW"`).
    #[serde(default)]
    pub current_range: Option<String>,
    /// The CC setpoint (A) the range holds.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub current_setting: Option<f64>,
}

/// Von and its latch on a PEL-3000, as the load reports them.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct EloadVon {
    /// Von (V): the input voltage at which the load starts to sink.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub von: Option<f64>,
    /// With the latch on, the load keeps sinking after the input falls back
    /// below Von; with it off, it stops. `None` if the load's reply was
    /// neither.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub von_latch: Option<bool>,
}

pub(crate) mod ops {
    use serde_json::{json, Value};

    use super::{CurrentRange, EloadMode, EloadRange, EloadVon};
    use crate::error::{Error, Result};
    use crate::wire::{net_command, unit, value_as, value_f64, EloadState, Op, Timeout};

    const ROLE: &str = "eload";

    pub(crate) fn state(name: &str) -> Op<EloadState> {
        Op {
            req: net_command(name, ROLE, "state", json!({}), Timeout::Default),
            parse: value_as::<EloadState>,
        }
    }

    pub(crate) fn set(name: &str, mode: EloadMode, value: f64) -> Op<()> {
        // Mode + setpoint is one composite /invoke box-side, so it applies
        // atomically under the instrument lock.
        Op {
            req: net_command(
                name,
                ROLE,
                mode.as_str(),
                json!({ "value": value }),
                Timeout::Default,
            ),
            parse: unit,
        }
    }

    pub(crate) fn enable(name: &str) -> Op<()> {
        Op {
            req: net_command(name, ROLE, "enable", json!({}), Timeout::Default),
            parse: unit,
        }
    }

    pub(crate) fn disable(name: &str) -> Op<()> {
        Op {
            req: net_command(name, ROLE, "disable", json!({}), Timeout::Default),
            parse: unit,
        }
    }

    pub(crate) fn setpoint(name: &str, mode: EloadMode) -> Op<f64> {
        Op {
            req: net_command(name, ROLE, mode.as_str(), json!({}), Timeout::Default),
            parse: value_f64,
        }
    }

    pub(crate) fn current_range(name: &str) -> Op<EloadRange> {
        Op {
            req: net_command(name, ROLE, "range", json!({}), Timeout::Default),
            parse: value_as::<EloadRange>,
        }
    }

    pub(crate) fn set_current_range(name: &str, range: CurrentRange) -> Op<EloadRange> {
        Op {
            req: net_command(
                name,
                ROLE,
                "range",
                json!({ "value": range.as_str() }),
                Timeout::Default,
            ),
            parse: value_as::<EloadRange>,
        }
    }

    pub(crate) fn von(name: &str, params: Value) -> Op<EloadVon> {
        Op {
            req: net_command(name, ROLE, "von", params, Timeout::Default),
            parse: value_as::<EloadVon>,
        }
    }

    pub(crate) fn read_von(name: &str) -> Op<EloadVon> {
        von(name, json!({}))
    }

    pub(crate) fn set_von_latch(name: &str, latch: bool) -> Op<EloadVon> {
        von(name, json!({ "latch": latch }))
    }

    /// The `von` params for a new Von. A value that is not finite would be
    /// sent as `null`, which the box reads as "no value" and answers with a
    /// read, so it is refused here along with a negative one.
    pub(crate) fn von_params(volts: f64) -> Result<Value> {
        if !volts.is_finite() || volts < 0.0 {
            return Err(Error::InvalidArgument(format!(
                "Von must be a finite, non-negative voltage, got {volts}"
            )));
        }
        Ok(json!({ "value": volts }))
    }
}

net_handle! {
    /// Handle for an electronic-load net.
    sync: Eload,
    async: AsyncEload,
    methods: {
        /// Read the full load state (mode, input enable, measurements, and
        /// on a PEL-3000 its Von, range and protection conditions).
        fn state() -> EloadState = ops::state;
        /// Switch to `mode` and apply `value` as its setpoint, atomically.
        fn set(mode: EloadMode, value: f64) -> () = ops::set;
        /// Read the stored setpoint for `mode`.
        fn setpoint(mode: EloadMode) -> f64 = ops::setpoint;
        /// Switch the load's input on, so it sinks current at the current
        /// setpoint (box >= 0.62.0; older boxes fail with
        /// [`crate::Error::UnsupportedByBox`]).
        fn enable() -> () = ops::enable, compat("enable", ">= 0.62.0");
        /// Switch the load's input off. Call this in test teardown (box >=
        /// 0.62.0).
        fn disable() -> () = ops::disable, compat("disable", ">= 0.62.0");
        /// Read the current range and the CC setpoint it holds (GW Instek
        /// PEL-3000 only; box >= 0.71.0).
        fn current_range() -> EloadRange = ops::current_range, compat("range", ">= 0.71.0");
        /// Change the current range and return the new range with the CC
        /// setpoint it brings back (GW Instek PEL-3000 only; box >= 0.71.0).
        /// Turn the input off first: the box refuses the change while it is
        /// on, because each range keeps its own setpoint.
        fn set_current_range(range: CurrentRange) -> EloadRange
            = ops::set_current_range, compat("range", ">= 0.71.0");
        /// Read Von and its latch (GW Instek PEL-3000 only; box >= 0.71.0).
        fn von() -> EloadVon = ops::read_von, compat("von", ">= 0.71.0");
        /// Turn the Von latch on or off, and return Von and the latch as the
        /// load reports them afterwards (GW Instek PEL-3000 only; box >=
        /// 0.71.0).
        fn set_von_latch(latch: bool) -> EloadVon
            = ops::set_von_latch, compat("von", ">= 0.71.0");
    }
}

#[cfg(feature = "blocking")]
impl Eload<'_> {
    /// Set Von, the input voltage (V) at which the load starts to sink, and
    /// return Von and the latch as the load reports them afterwards (GW
    /// Instek PEL-3000 only; box >= 0.71.0). A negative or non-finite value
    /// fails with [`crate::Error::InvalidArgument`] before any request.
    pub fn set_von(&self, volts: f64) -> crate::error::Result<EloadVon> {
        let params = ops::von_params(volts)?;
        self.client
            .run(ops::von(&self.name, params))
            .map_err(|e| crate::wire::action_compat(e, "von", ELOAD_RANGE_VON_SINCE))
    }
}

#[cfg(feature = "async")]
impl AsyncEload<'_> {
    /// See [`Eload::set_von`].
    pub async fn set_von(&self, volts: f64) -> crate::error::Result<EloadVon> {
        let params = ops::von_params(volts)?;
        self.client
            .run(ops::von(&self.name, params))
            .await
            .map_err(|e| crate::wire::action_compat(e, "von", ELOAD_RANGE_VON_SINCE))
    }
}

#[cfg(test)]
mod tests {
    use super::ops::von_params;
    use crate::Error;

    #[test]
    fn von_params_refuse_what_the_box_would_misread_or_refuse() {
        assert_eq!(von_params(1.5).unwrap(), serde_json::json!({"value": 1.5}));
        assert_eq!(von_params(0.0).unwrap(), serde_json::json!({"value": 0.0}));
        for bad in [-0.1, f64::NAN, f64::INFINITY] {
            assert!(
                matches!(von_params(bad), Err(Error::InvalidArgument(_))),
                "{bad}"
            );
        }
    }
}
