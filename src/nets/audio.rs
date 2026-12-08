//! Audio nets (box >= 0.69.0): a microphone on the box (the one in a
//! Logitech BRIO) that listens to a device and reports how loud it is, for
//! checks such as "is the motor vibrating" or "did the buzzer stop".
//!
//! ```no_run
//! # #[cfg(feature = "blocking")]
//! # fn demo() -> lager::Result<()> {
//! use lager::{LagerBox, Threshold};
//!
//! let lager = LagerBox::from_env()?;
//! let mic = lager.audio("mic1");
//! let band = Some((150.0, 300.0));
//!
//! // With the motor off: how loud is the bench in the motor's band?
//! let floor = mic.noise_floor(1.0, band)?;
//! // ... turn the motor on ...
//! assert!(mic.is_sound_present(1.0, band, Threshold::over_baseline(floor))?);
//! # Ok(())
//! # }
//! # fn main() {}
//! ```
//!
//! Levels are dBFS against 16-bit full scale: a full-scale sine reads about
//! -3 dBFS RMS, and silence reads -120 dBFS rather than minus infinity. A
//! `band` of `(low_hz, high_hz)` measures only that frequency range, where a
//! motor's hum shows long before it changes the room's overall level. The
//! *detection level* that [`Audio::detect`] and the waits compare against a
//! [`Threshold`] is the band level when a band is given and the overall RMS
//! level when not.
//!
//! There is no default threshold, because the right one depends on the
//! bench: measure [`Audio::noise_floor`] with the device idle and ask for
//! sound a margin above it. The box records at 48 kHz, mono.
//!
//! The box checks every request before it listens: a duration or timeout
//! outside 0.1 to 60 s (30 s for [`Audio::record`]), a band that is not
//! `0 <= low < high <= 24000`, or a threshold stated two ways fails with
//! [`crate::Error::Box`] (HTTP 400) naming the reason. A microphone that is
//! not plugged in fails with HTTP 502. The box lists `audio` in
//! [`crate::BoxCapabilities::net_command_roles`] when it serves this role;
//! an older box cannot hold an `audio` net, so it answers HTTP 404 (net not
//! found).

use serde::Deserialize;

use super::net_handle;

/// Box software that first served the `audio` role (lager v0.69.0).
pub const AUDIO_SINCE: &str = ">= 0.69.0";

/// The level that counts as sound, for [`Audio::detect`] and the waits.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum Threshold {
    /// Sound is a detection level over this many dBFS.
    Absolute(f64),
    /// Sound is a detection level over `baseline_dbfs + margin_db`. The
    /// baseline is an [`Audio::noise_floor`] measured with the device idle;
    /// with `margin_db` of `None` the box adds 10 dB.
    OverBaseline {
        /// The idle level, from [`Audio::noise_floor`].
        baseline_dbfs: f64,
        /// dB over the baseline; `None` means the box default of 10 dB.
        margin_db: Option<f64>,
    },
}

impl Threshold {
    /// Sound is anything over `dbfs`.
    pub fn absolute(dbfs: f64) -> Self {
        Threshold::Absolute(dbfs)
    }

    /// Sound is anything 10 dB (the box default) over `baseline_dbfs`.
    pub fn over_baseline(baseline_dbfs: f64) -> Self {
        Threshold::OverBaseline {
            baseline_dbfs,
            margin_db: None,
        }
    }

    /// Sound is anything `margin_db` over `baseline_dbfs`.
    pub fn over_baseline_by(baseline_dbfs: f64, margin_db: f64) -> Self {
        Threshold::OverBaseline {
            baseline_dbfs,
            margin_db: Some(margin_db),
        }
    }
}

/// The levels of one capture, from [`Audio::level`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct AudioLevel {
    /// Overall RMS level, dBFS.
    pub rms_dbfs: f64,
    /// Peak sample level, dBFS.
    pub peak_dbfs: f64,
    /// The strongest frequency in Hz, inside the band when one was given;
    /// `None` when the capture has no clear peak.
    #[serde(default)]
    pub dominant_hz: Option<f64>,
    /// The band measured, when one was given.
    #[serde(default)]
    pub band_hz: Option<(f64, f64)>,
    /// The level inside the band, dBFS, when one was given.
    #[serde(default)]
    pub band_dbfs: Option<f64>,
    /// Seconds of audio actually captured.
    pub duration_s: f64,
    /// Samples per second (48000).
    pub sample_rate: u32,
    /// The ALSA id of the sound card the box captured from.
    pub card: String,
}

/// The idle level of a capture, from [`Audio::noise_floor_report`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct NoiseFloor {
    /// The detection level, dBFS: the band level with a band, the overall
    /// RMS level without one.
    pub level_dbfs: f64,
    /// The band measured, when one was given.
    #[serde(default)]
    pub band_hz: Option<(f64, f64)>,
    /// Seconds of audio actually captured.
    pub duration_s: f64,
    /// The ALSA id of the sound card the box captured from.
    pub card: String,
}

/// The answer and measurement of one [`Audio::detect`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct AudioDetection {
    /// Whether the detection level was over the threshold.
    pub present: bool,
    /// The detection level, dBFS.
    pub level_dbfs: f64,
    /// The threshold it was compared with, dBFS.
    pub threshold_dbfs: f64,
    /// The band measured, when one was given.
    #[serde(default)]
    pub band_hz: Option<(f64, f64)>,
    /// The strongest frequency in Hz, inside the band when one was given.
    #[serde(default)]
    pub dominant_hz: Option<f64>,
    /// Seconds of audio actually captured.
    pub duration_s: f64,
    /// The ALSA id of the sound card the box captured from.
    pub card: String,
}

/// How one [`Audio::wait_for_sound_report`] or
/// [`Audio::wait_for_silence_report`] ended.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct AudioWait {
    /// Whether the condition was met before the timeout.
    pub met: bool,
    /// Seconds of audio from the start of listening to the first quarter
    /// second window that met the condition; `None` when it was not met.
    #[serde(default)]
    pub after_s: Option<f64>,
    /// The level of the window that met the condition, or of the last
    /// window heard; `None` if no window was heard.
    #[serde(default)]
    pub level_dbfs: Option<f64>,
    /// The threshold, dBFS.
    pub threshold_dbfs: f64,
    /// Wall-clock seconds spent listening, when the condition was not met.
    #[serde(default)]
    pub waited_s: Option<f64>,
    /// The ALSA id of the sound card the box captured from.
    pub card: String,
}

/// A recording, from [`Audio::record`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct AudioRecording {
    /// A mono 16-bit WAV file, ready to write to disk.
    pub wav: Vec<u8>,
    /// Seconds of audio recorded.
    pub duration_s: f64,
    /// Samples per second (48000).
    pub sample_rate: u32,
    /// The ALSA id of the sound card the box captured from.
    pub card: String,
}

pub(crate) mod ops {
    use std::time::Duration;

    use serde::Deserialize;
    use serde_json::{json, Value};

    use super::{AudioDetection, AudioLevel, AudioRecording, AudioWait, NoiseFloor, Threshold};
    use crate::error::{Error, Result};
    use crate::nets::debug::base64_decode;
    use crate::wire::{net_command, value_as, CommandResponse, Op, Timeout};

    const ROLE: &str = "audio";

    /// The box listens for `seconds` (at most 60) after it opens the sound
    /// card; the rest covers opening the card, the start-up transient it
    /// throws away, and the round trip. An invalid value gets the same room,
    /// and the box refuses it at once.
    fn budget(seconds: f64) -> Timeout {
        let listen = if seconds.is_finite() {
            seconds.clamp(0.0, 60.0)
        } else {
            0.0
        };
        Timeout::After(Duration::from_secs_f64(listen + 30.0))
    }

    fn params(duration_key: &str, seconds: f64, band: Option<(f64, f64)>) -> Value {
        let mut params = json!({ duration_key: seconds });
        if let Some((low, high)) = band {
            params["band"] = json!([low, high]);
        }
        params
    }

    fn with_threshold(mut params: Value, threshold: Threshold) -> Value {
        match threshold {
            Threshold::Absolute(dbfs) => params["threshold_dbfs"] = json!(dbfs),
            Threshold::OverBaseline {
                baseline_dbfs,
                margin_db,
            } => {
                params["baseline_dbfs"] = json!(baseline_dbfs);
                if let Some(margin) = margin_db {
                    params["margin_db"] = json!(margin);
                }
            }
        }
        params
    }

    pub(crate) fn level(name: &str, duration: f64, band: Option<(f64, f64)>) -> Op<AudioLevel> {
        Op {
            req: net_command(
                name,
                ROLE,
                "level",
                params("duration", duration, band),
                budget(duration),
            ),
            parse: value_as::<AudioLevel>,
        }
    }

    pub(crate) fn noise_floor_report(
        name: &str,
        duration: f64,
        band: Option<(f64, f64)>,
    ) -> Op<NoiseFloor> {
        Op {
            req: net_command(
                name,
                ROLE,
                "noise-floor",
                params("duration", duration, band),
                budget(duration),
            ),
            parse: value_as::<NoiseFloor>,
        }
    }

    fn parse_floor(resp: CommandResponse) -> Result<f64> {
        Ok(value_as::<NoiseFloor>(resp)?.level_dbfs)
    }

    pub(crate) fn noise_floor(name: &str, duration: f64, band: Option<(f64, f64)>) -> Op<f64> {
        Op {
            req: noise_floor_report(name, duration, band).req,
            parse: parse_floor,
        }
    }

    pub(crate) fn detect(
        name: &str,
        duration: f64,
        band: Option<(f64, f64)>,
        threshold: Threshold,
    ) -> Op<AudioDetection> {
        Op {
            req: net_command(
                name,
                ROLE,
                "detect",
                with_threshold(params("duration", duration, band), threshold),
                budget(duration),
            ),
            parse: value_as::<AudioDetection>,
        }
    }

    fn parse_present(resp: CommandResponse) -> Result<bool> {
        Ok(value_as::<AudioDetection>(resp)?.present)
    }

    pub(crate) fn is_sound_present(
        name: &str,
        duration: f64,
        band: Option<(f64, f64)>,
        threshold: Threshold,
    ) -> Op<bool> {
        Op {
            req: detect(name, duration, band, threshold).req,
            parse: parse_present,
        }
    }

    fn wait(
        name: &str,
        action: &str,
        timeout: f64,
        band: Option<(f64, f64)>,
        threshold: Threshold,
    ) -> Op<AudioWait> {
        Op {
            req: net_command(
                name,
                ROLE,
                action,
                with_threshold(params("timeout", timeout, band), threshold),
                budget(timeout),
            ),
            parse: value_as::<AudioWait>,
        }
    }

    fn parse_after(resp: CommandResponse) -> Result<Option<f64>> {
        let wait = value_as::<AudioWait>(resp)?;
        Ok(if wait.met { wait.after_s } else { None })
    }

    pub(crate) fn wait_for_sound_report(
        name: &str,
        timeout: f64,
        band: Option<(f64, f64)>,
        threshold: Threshold,
    ) -> Op<AudioWait> {
        wait(name, "wait-for-sound", timeout, band, threshold)
    }

    pub(crate) fn wait_for_silence_report(
        name: &str,
        timeout: f64,
        band: Option<(f64, f64)>,
        threshold: Threshold,
    ) -> Op<AudioWait> {
        wait(name, "wait-for-silence", timeout, band, threshold)
    }

    pub(crate) fn wait_for_sound(
        name: &str,
        timeout: f64,
        band: Option<(f64, f64)>,
        threshold: Threshold,
    ) -> Op<Option<f64>> {
        Op {
            req: wait_for_sound_report(name, timeout, band, threshold).req,
            parse: parse_after,
        }
    }

    pub(crate) fn wait_for_silence(
        name: &str,
        timeout: f64,
        band: Option<(f64, f64)>,
        threshold: Threshold,
    ) -> Op<Option<f64>> {
        Op {
            req: wait_for_silence_report(name, timeout, band, threshold).req,
            parse: parse_after,
        }
    }

    #[derive(Deserialize)]
    struct Recorded {
        wav_base64: String,
        duration_s: f64,
        sample_rate: u32,
        card: String,
    }

    fn parse_recording(resp: CommandResponse) -> Result<AudioRecording> {
        let rec: Recorded = value_as(resp)?;
        let wav = base64_decode(&rec.wav_base64).ok_or_else(|| {
            Error::Decode("recording 'wav_base64' is not valid base64".to_string())
        })?;
        Ok(AudioRecording {
            wav,
            duration_s: rec.duration_s,
            sample_rate: rec.sample_rate,
            card: rec.card,
        })
    }

    pub(crate) fn record(name: &str, duration: f64) -> Op<AudioRecording> {
        Op {
            req: net_command(
                name,
                ROLE,
                "record",
                json!({ "duration": duration }),
                budget(duration),
            ),
            parse: parse_recording,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_budget_covers_the_listen_and_never_panics() {
            let secs = |t: Timeout| match t {
                Timeout::After(d) => d.as_secs_f64(),
                other => panic!("{other:?}"),
            };
            assert_eq!(secs(budget(1.0)), 31.0);
            assert_eq!(secs(budget(60.0)), 90.0);
            assert_eq!(secs(budget(1e9)), 90.0);
            assert_eq!(secs(budget(-5.0)), 30.0);
            assert_eq!(secs(budget(f64::NAN)), 30.0);
            assert_eq!(secs(budget(f64::INFINITY)), 30.0);
        }

        #[test]
        fn a_threshold_is_sent_one_way_only() {
            let p = |t| with_threshold(json!({}), t);
            assert_eq!(
                p(Threshold::absolute(-40.0)),
                json!({"threshold_dbfs": -40.0})
            );
            assert_eq!(
                p(Threshold::over_baseline(-70.0)),
                json!({"baseline_dbfs": -70.0})
            );
            assert_eq!(
                p(Threshold::over_baseline_by(-70.0, 6.0)),
                json!({"baseline_dbfs": -70.0, "margin_db": 6.0})
            );
        }
    }
}

net_handle! {
    /// Handle for an audio (microphone) net. See [`crate::nets::audio`].
    sync: Audio,
    async: AsyncAudio,
    methods: {
        /// Listen for `duration` seconds and report the levels; with a
        /// `band`, also the level inside it.
        fn level(duration: f64, band: Option<(f64, f64)>) -> AudioLevel = ops::level;
        /// The detection level in dBFS with the device idle, for use as
        /// [`Threshold::over_baseline`]. Use the same `band` here as in the
        /// checks that compare against it.
        fn noise_floor(duration: f64, band: Option<(f64, f64)>) -> f64 = ops::noise_floor;
        /// [`Audio::noise_floor`] with the band and capture details.
        fn noise_floor_report(duration: f64, band: Option<(f64, f64)>) -> NoiseFloor
            = ops::noise_floor_report;
        /// Whether the detection level over `duration` seconds is over the
        /// threshold.
        fn is_sound_present(duration: f64, band: Option<(f64, f64)>, threshold: Threshold) -> bool
            = ops::is_sound_present;
        /// [`Audio::is_sound_present`] with the measurement, which is what
        /// to print when a check fails.
        fn detect(duration: f64, band: Option<(f64, f64)>, threshold: Threshold) -> AudioDetection
            = ops::detect;
        /// Listen until a quarter second window is over the threshold.
        /// Returns the seconds of audio heard before it, or `None` if
        /// `timeout` seconds (at most 60) pass without one.
        fn wait_for_sound(timeout: f64, band: Option<(f64, f64)>, threshold: Threshold)
            -> Option<f64> = ops::wait_for_sound;
        /// Listen until a quarter second window is at or under the
        /// threshold. Returns the seconds of audio heard before it, or
        /// `None` if `timeout` seconds (at most 60) pass without one.
        fn wait_for_silence(timeout: f64, band: Option<(f64, f64)>, threshold: Threshold)
            -> Option<f64> = ops::wait_for_silence;
        /// [`Audio::wait_for_sound`] with the levels heard.
        fn wait_for_sound_report(timeout: f64, band: Option<(f64, f64)>, threshold: Threshold)
            -> AudioWait = ops::wait_for_sound_report;
        /// [`Audio::wait_for_silence`] with the levels heard.
        fn wait_for_silence_report(timeout: f64, band: Option<(f64, f64)>, threshold: Threshold)
            -> AudioWait = ops::wait_for_silence_report;
        /// Record `duration` seconds (at most 30) and return a mono 48 kHz
        /// WAV file.
        fn record(duration: f64) -> AudioRecording = ops::record;
    }
}
