//! Webcam nets: MJPEG streaming from USB cameras attached to the box, for
//! visually observing a DUT during tests.
//!
//! Box software 0.70.0 added the parts a script uses to look closely:
//! [`Webcam::view`] / [`Webcam::set_view`] read and move the stream's zoom,
//! pan and orientation, [`Webcam::snapshot_with`] takes a still of part of
//! the picture without changing the stream, [`Webcam::record`] returns a
//! short MP4 video, and [`Webcam::status_detail`] describes the running
//! stream. Positions are fractions of the picture: `(0, 0)` is the top left
//! and `(1, 1)` the bottom right, at every resolution and zoom.
//!
//! The crate checks each request against the limits the box enforces and
//! answers [`Error::InvalidArgument`](crate::Error::InvalidArgument) before
//! anything is sent. On a box older than 0.70.0 the new calls fail with
//! [`Error::UnsupportedByBox`](crate::Error::UnsupportedByBox). A stream
//! started before the box was updated fails them with
//! [`Error::StreamRestartRequired`](crate::Error::StreamRestartRequired):
//! stop it and start it again.

use serde::Deserialize;

use super::net_handle;
use crate::wire::lenient;
pub use crate::wire::{WebcamStatus, WebcamStream};

/// Box software that serves [`Webcam::view`], [`Webcam::set_view`],
/// [`Webcam::record`], the [`SnapshotOptions`] and the `stream` detail of
/// [`Webcam::status_detail`].
pub const WEBCAM_VIEW_SINCE: &str = ">= 0.70.0";

/// The zoom range the stream clamps a [`ViewChange::zoom`] into.
pub const VIEW_ZOOM_RANGE: (f64, f64) = (1.0, 4.0);
/// The zoom range a still about a point ([`SnapshotOptions::zoom`]) accepts.
/// Wider than the stream's: a still is cut from the frame and never scaled
/// back up.
pub const STILL_ZOOM_RANGE: (f64, f64) = (1.0, 32.0);
/// The length range of a recording, in seconds ([`RecordOptions::duration_s`]).
pub const RECORD_DURATION_RANGE_S: (f64, f64) = (0.5, 60.0);
/// The frame-rate range of a recording ([`RecordOptions::fps`]).
pub const RECORD_FPS_RANGE: (f64, f64) = (1.0, 60.0);
/// The smallest `max_size` a still or a recording accepts, in pixels.
pub const MAX_SIZE_MIN: u32 = 16;
/// The size at which the box stops a recording, because the video travels
/// whole in one answer. [`RecordedVideo::truncated`] is `"size"` then.
pub const RECORD_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// A part of the picture, as fractions of it: `(x1, y1)` the top left
/// corner and `(x2, y2)` the bottom right.
///
/// The box pulls a corner outside `0..=1` to the edge of the picture; what
/// is left must not be empty (`x1 < x2` and `y1 < y2`).
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct WebcamRegion {
    /// Left edge.
    pub x1: f64,
    /// Top edge.
    pub y1: f64,
    /// Right edge.
    pub x2: f64,
    /// Bottom edge.
    pub y2: f64,
}

impl WebcamRegion {
    /// The region from `(x1, y1)` to `(x2, y2)`.
    pub fn new(x1: f64, y1: f64, x2: f64, y2: f64) -> Self {
        WebcamRegion { x1, y1, x2, y2 }
    }

    /// The whole picture.
    pub fn full() -> Self {
        WebcamRegion::new(0.0, 0.0, 1.0, 1.0)
    }
}

/// A clockwise turn of the picture, for [`ViewChange::rotate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rotation {
    /// Upright, as the camera delivers it.
    Deg0,
    /// A quarter turn clockwise.
    Deg90,
    /// A half turn.
    Deg180,
    /// Three quarter turns clockwise.
    Deg270,
}

impl Rotation {
    /// The turn in degrees, as the box takes and reports it.
    pub fn degrees(self) -> u16 {
        match self {
            Rotation::Deg0 => 0,
            Rotation::Deg90 => 90,
            Rotation::Deg180 => 180,
            Rotation::Deg270 => 270,
        }
    }
}

/// A change to the stream's view, for [`Webcam::set_view`]. Every field is
/// optional, and the fields that are set apply in one checked step. The view
/// changes for everyone who watches the stream, and the box keeps it for the
/// net; to look at part of the picture without that, use
/// [`Webcam::snapshot_with`].
///
/// A zoom outside [`VIEW_ZOOM_RANGE`], or a center too near an edge for the
/// zoom, is pulled to the nearest value that works and named in
/// [`WebcamView::clamped`]. Anything else that cannot be applied is an error,
/// and nothing changes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ViewChange {
    /// Set the zoom (1 to 4). Not with `zoom_by` or `region`.
    pub zoom: Option<f64>,
    /// Multiply the zoom: 2 zooms in to twice as close, 0.5 zooms out.
    /// Greater than 0. Not with `zoom` or `region`.
    pub zoom_by: Option<f64>,
    /// Put this horizontal position in the middle, as a fraction of the
    /// picture. Not with `dx` or `region`.
    pub x: Option<f64>,
    /// Put this vertical position in the middle. Not with `dy` or `region`.
    pub y: Option<f64>,
    /// Move the view right (left when negative) by this many widths of what
    /// is on screen: 0.5 moves half a screen. Not with `x` or `region`.
    pub dx: Option<f64>,
    /// Move the view down (up when negative) by this many heights of what
    /// is on screen. Not with `y` or `region`.
    pub dy: Option<f64>,
    /// Zoom and pan to show this part of the picture. Sets the zoom and the
    /// center, so not with `zoom`, `zoom_by`, `x`, `y`, `dx` or `dy`.
    pub region: Option<WebcamRegion>,
    /// Turn the picture. The pan follows, so the same part of the scene
    /// stays in view.
    pub rotate: Option<Rotation>,
    /// Mirror the picture left to right (`true`), or stop (`false`).
    pub flip_h: Option<bool>,
    /// Mirror the picture top to bottom (`true`), or stop (`false`).
    pub flip_v: Option<bool>,
    /// Go back to 1x and the middle of the picture before the rest applies.
    pub reset: bool,
}

/// The stream's view, from [`Webcam::view`] and [`Webcam::set_view`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct WebcamView {
    /// Zoom (1 to 4).
    pub zoom: f64,
    /// Horizontal center of what is on screen, as a fraction of the picture.
    pub x: f64,
    /// Vertical center of what is on screen.
    pub y: f64,
    /// Clockwise turn in degrees: 0, 90, 180 or 270.
    #[serde(default)]
    pub rotate: u16,
    /// Mirrored left to right.
    #[serde(default)]
    pub flip_h: bool,
    /// Mirrored top to bottom.
    #[serde(default)]
    pub flip_v: bool,
    /// The part of the picture on screen.
    #[serde(default)]
    pub region: Option<WebcamRegion>,
    /// Width of the picture in pixels, after the turn.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub width: Option<i64>,
    /// Height of the picture in pixels, after the turn.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub height: Option<i64>,
    /// The fields of a [`ViewChange`] that were pulled into range (`"zoom"`,
    /// `"x"`, `"y"`). Empty for a read, and for a change that applied as
    /// asked.
    #[serde(default)]
    pub clamped: Vec<String>,
}

/// Options for [`Webcam::snapshot_with`]. All optional; with none set, the
/// still is the picture the stream shows.
///
/// A still of a part of the picture (`region`, or `center` with `zoom`)
/// keeps the camera's own pixels and leaves the stream alone. Add
/// `full_res` for the most detail the camera has.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SnapshotOptions {
    /// Only this part of the picture. Not with `center`/`zoom`.
    pub region: Option<WebcamRegion>,
    /// With `zoom`: the point `(x, y)` to zoom in on, as fractions of the
    /// picture.
    pub center: Option<(f64, f64)>,
    /// With `center`: how many times closer to that point, 1 to 32.
    pub zoom: Option<f64>,
    /// Take the frame at the camera's largest resolution of the stream's
    /// aspect ratio. The stream stops for 2 to 4 seconds while the camera
    /// switches mode and back.
    pub full_res: bool,
    /// Scale the still down to this many pixels on its longer side
    /// ([`MAX_SIZE_MIN`] or more).
    pub max_size: Option<u32>,
    /// Draw a coordinate grid, labeled in the fractions that `region` and
    /// `center` take.
    pub grid: bool,
    /// Wait for a frame the camera took after the request.
    pub fresh: bool,
}

/// A still from [`Webcam::snapshot_with`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct WebcamSnapshot {
    /// The JPEG file.
    pub jpeg: Vec<u8>,
    /// What the still shows. Always present when options were given (the
    /// call fails instead); `None` for a plain still from a box or stream
    /// older than 0.70.0.
    pub frame: Option<SnapshotFrame>,
}

/// The size of a picture, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct FrameSize {
    /// Width.
    pub width: i64,
    /// Height.
    pub height: i64,
}

/// What a still shows, as the box describes it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct SnapshotFrame {
    /// Width of the still in pixels.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub width: Option<i64>,
    /// Height of the still in pixels.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub height: Option<i64>,
    /// The part of the picture in the still.
    #[serde(default)]
    pub region: Option<WebcamRegion>,
    /// The size of the whole picture it was cut from.
    #[serde(default)]
    pub source: Option<FrameSize>,
    /// Pixels of the still per camera pixel: above 1 when the stream's zoom
    /// scaled the picture up.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub scale: Option<f64>,
    /// Whether a coordinate grid is drawn on it.
    #[serde(default)]
    pub grid: bool,
    /// Whether it is the camera's frame as delivered, with no view applied.
    #[serde(default)]
    pub raw: bool,
    /// The frame's number in the stream.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub seq: Option<i64>,
    /// Seconds between the camera taking the frame and the box sending it.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub age: Option<f64>,
}

/// Options for [`Webcam::record`].
#[derive(Debug, Clone, PartialEq)]
pub struct RecordOptions {
    /// How long to record, in seconds: 0.5 to 60. The call returns when the
    /// recording is over. Defaults to 5.
    pub duration_s: f64,
    /// Frames per second, 1 to 60. `None`: the rate of the stream's mode,
    /// 30 at most.
    pub fps: Option<f64>,
    /// The longer side of the video in pixels ([`MAX_SIZE_MIN`] or more).
    /// `None`: 640, which keeps a minute of video well under
    /// [`RECORD_MAX_BYTES`].
    pub max_size: Option<u32>,
}

impl RecordOptions {
    /// A recording of `duration_s` seconds, at the default rate and size.
    pub fn new(duration_s: f64) -> Self {
        RecordOptions {
            duration_s,
            fps: None,
            max_size: None,
        }
    }
}

impl Default for RecordOptions {
    fn default() -> Self {
        RecordOptions::new(5.0)
    }
}

/// A short video from [`Webcam::record`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct WebcamRecording {
    /// The MP4 file (MPEG-4 Part 2 video).
    pub mp4: Vec<u8>,
    /// What the video holds.
    pub video: RecordedVideo,
}

/// What a recording holds, as the box describes it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct RecordedVideo {
    /// Width in pixels.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub width: Option<i64>,
    /// Height in pixels.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub height: Option<i64>,
    /// Frames per second.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub fps: Option<f64>,
    /// Frames in the video.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub frames: Option<i64>,
    /// How many different camera frames those are. Fewer than `frames` when
    /// the camera delivered slower than the video's rate.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub camera_frames: Option<i64>,
    /// The longest time, in seconds, the camera delivered no new frame.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub stalled_s: Option<f64>,
    /// How long the video plays, in seconds.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub duration_s: Option<f64>,
    /// `None`, or why the video is shorter than asked for: `"size"` (the
    /// file reached [`RECORD_MAX_BYTES`]) or `"slow"` (the box could not
    /// encode at the rate asked for, so the video plays too fast).
    #[serde(default)]
    pub truncated: Option<String>,
    /// The video codec (`"mp4v"`).
    #[serde(default)]
    pub codec: Option<String>,
}

/// A camera mode: a size and a frame rate.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct CameraMode {
    /// Width in pixels.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub width: Option<i64>,
    /// Height in pixels.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub height: Option<i64>,
    /// Frames per second.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub fps: Option<f64>,
}

/// A size the camera offers, with each frame rate it offers at that size.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct CameraModes {
    /// Width in pixels.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub width: Option<i64>,
    /// Height in pixels.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub height: Option<i64>,
    /// Frame rates, fastest first.
    #[serde(default)]
    pub fps: Vec<f64>,
}

/// What a running stream says about its picture, in
/// [`WebcamStatus::stream`] from [`Webcam::status_detail`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct WebcamStreamDetail {
    /// Zoom.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub zoom: Option<f64>,
    /// Horizontal center of what is on screen.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub x: Option<f64>,
    /// Vertical center of what is on screen.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub y: Option<f64>,
    /// Clockwise turn in degrees.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub rotate: Option<i64>,
    /// Mirrored left to right.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub flip_h: Option<bool>,
    /// Mirrored top to bottom.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub flip_v: Option<bool>,
    /// The part of the picture on screen.
    #[serde(default)]
    pub region: Option<WebcamRegion>,
    /// Width of the picture in pixels.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub width: Option<i64>,
    /// Height of the picture in pixels.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub height: Option<i64>,
    /// The camera's name, when the box can tell.
    #[serde(default, deserialize_with = "lenient::opt_string")]
    pub model: Option<String>,
    /// Measured frames per second; 0 once the camera stops delivering.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub fps: Option<f64>,
    /// Seconds since the newest frame; `None` before the first. A value that
    /// keeps growing means the camera stopped delivering.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub frame_age: Option<f64>,
    /// Whether the camera is open. It opens on the first request for a
    /// frame, so `false` with no frame yet means nobody has asked.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub capturing: Option<bool>,
    /// macOS only: whether the stream may use the camera (`"granted"`,
    /// `"waiting"`, `"denied"`, `"restricted"`).
    #[serde(default, deserialize_with = "lenient::opt_string")]
    pub camera_access: Option<String>,
    /// The capture mode in use.
    #[serde(default)]
    pub mode: Option<CameraMode>,
    /// Why the requested mode could not be used, when it could not.
    #[serde(default, deserialize_with = "lenient::opt_string")]
    pub mode_error: Option<String>,
    /// The modes the camera offers.
    #[serde(default)]
    pub modes: Vec<CameraModes>,
    /// The mode a [`SnapshotOptions::full_res`] still is taken in.
    #[serde(default)]
    pub full_res: Option<CameraMode>,
}

pub(crate) mod ops {
    use std::time::Duration;

    use serde_json::{json, Map, Value};

    use super::{
        RecordOptions, RecordedVideo, SnapshotFrame, SnapshotOptions, ViewChange, WebcamRecording,
        WebcamRegion, WebcamSnapshot, WebcamView, MAX_SIZE_MIN, RECORD_DURATION_RANGE_S,
        RECORD_FPS_RANGE, STILL_ZOOM_RANGE, WEBCAM_VIEW_SINCE,
    };
    use crate::error::{Error, Result};
    use crate::nets::debug::base64_decode;
    use crate::wire::{
        net_command, unknown_action_compat, value_as, CommandResponse, Op, Timeout, WebcamStatus,
        WebcamStream,
    };

    const ROLE: &str = "webcam";

    /// The box's word for a stream whose streamer predates the request
    /// (`_webcam_older_stream` in the box's `net_command.py`).
    const OLDER_STREAM: &str = "was started by an older box version";

    /// The box gives each request to its streamer 8 s.
    const STREAM_TIMEOUT: Duration = Duration::from_secs(20);
    /// A detailed status makes three requests to the streamer.
    const DETAIL_TIMEOUT: Duration = Duration::from_secs(30);
    /// A full-resolution still reopens the camera twice; the box allows it
    /// 30 s. The CLI's figure.
    const FULL_RES_TIMEOUT: Duration = Duration::from_secs(45);
    /// Added to a recording's length: the box waits 15 s more than that for
    /// the stream, then sends the video. The CLI's figure.
    const RECORD_MARGIN: Duration = Duration::from_secs(30);

    fn invalid(message: impl Into<String>) -> Error {
        Error::InvalidArgument(message.into())
    }

    fn finite(value: f64, name: &str) -> Result<f64> {
        if value.is_finite() {
            Ok(value)
        } else {
            Err(invalid(format!("{name} must be a finite number")))
        }
    }

    fn in_range(value: f64, name: &str, (low, high): (f64, f64), unit: &str) -> Result<f64> {
        let value = finite(value, name)?;
        if (low..=high).contains(&value) {
            Ok(value)
        } else {
            Err(invalid(format!(
                "{name} must be from {low} to {high}{unit}"
            )))
        }
    }

    fn max_size(value: Option<u32>) -> Result<Option<u32>> {
        match value {
            Some(pixels) if pixels < MAX_SIZE_MIN => Err(invalid(format!(
                "max_size must be a whole number of pixels, {MAX_SIZE_MIN} or more"
            ))),
            other => Ok(other),
        }
    }

    /// The region as the box takes it, checked as the box checks it: each
    /// corner a finite number, pulled into the picture, and not empty.
    fn region(region: &WebcamRegion) -> Result<Value> {
        let corners = [region.x1, region.y1, region.x2, region.y2];
        let mut pulled = [0.0; 4];
        for (at, corner) in pulled.iter_mut().zip(corners) {
            *at = finite(corner, "region")?.clamp(0.0, 1.0);
        }
        if pulled[2] <= pulled[0] || pulled[3] <= pulled[1] {
            return Err(invalid(
                "region is empty: it needs x1 < x2 and y1 < y2, as fractions of the picture \
                 from 0 to 1",
            ));
        }
        Ok(json!(corners))
    }

    /// The `view` params for a change, or the error the box would answer.
    pub(crate) fn view_params(change: &ViewChange) -> Result<Value> {
        for (a, a_set, b, b_set) in [
            (
                "zoom",
                change.zoom.is_some(),
                "zoom_by",
                change.zoom_by.is_some(),
            ),
            ("x", change.x.is_some(), "dx", change.dx.is_some()),
            ("y", change.y.is_some(), "dy", change.dy.is_some()),
        ] {
            if a_set && b_set {
                return Err(invalid(format!("give {a} or {b}, not both")));
            }
        }
        let numbers = [
            ("zoom", change.zoom),
            ("zoom_by", change.zoom_by),
            ("x", change.x),
            ("y", change.y),
            ("dx", change.dx),
            ("dy", change.dy),
        ];
        let mut params = Map::new();
        if let Some(r) = &change.region {
            let taken: Vec<&str> = numbers
                .iter()
                .filter(|(_, v)| v.is_some())
                .map(|(name, _)| *name)
                .collect();
            if !taken.is_empty() {
                return Err(invalid(format!(
                    "region sets the zoom and the center; leave out {}",
                    taken.join(", ")
                )));
            }
            params.insert("region".into(), region(r)?);
        }
        for (name, value) in numbers {
            if let Some(value) = value {
                params.insert(name.into(), json!(finite(value, name)?));
            }
        }
        if let Some(factor) = change.zoom_by {
            if factor <= 0.0 {
                return Err(invalid("zoom_by must be greater than 0"));
            }
        }
        if let Some(rotate) = change.rotate {
            params.insert("rotate".into(), json!(rotate.degrees()));
        }
        for (name, value) in [("flip_h", change.flip_h), ("flip_v", change.flip_v)] {
            if let Some(on) = value {
                params.insert(name.into(), json!(on));
            }
        }
        if change.reset {
            params.insert("reset".into(), json!(true));
        }
        Ok(Value::Object(params))
    }

    /// The `snapshot` params for some options, or the error the box would
    /// answer. `{}` for none.
    pub(crate) fn snapshot_params(options: &SnapshotOptions) -> Result<Value> {
        let mut params = Map::new();
        match (options.center, options.zoom) {
            (None, None) => {}
            _ if options.region.is_some() => {
                return Err(invalid("give a region, or a center and a zoom, not both"))
            }
            (Some((x, y)), Some(zoom)) => {
                let zoom = in_range(zoom, "zoom", STILL_ZOOM_RANGE, "")?;
                let center = [finite(x, "center x")?, finite(y, "center y")?];
                params.insert("center".into(), json!(center));
                params.insert("zoom".into(), json!(zoom));
            }
            _ => {
                return Err(invalid(
                    "a still about a point needs a center (x, y) and a zoom",
                ))
            }
        }
        if let Some(r) = &options.region {
            params.insert("region".into(), region(r)?);
        }
        if let Some(pixels) = max_size(options.max_size)? {
            params.insert("max_size".into(), json!(pixels));
        }
        for (name, on) in [
            ("full_res", options.full_res),
            ("grid", options.grid),
            ("fresh", options.fresh),
        ] {
            if on {
                params.insert(name.into(), json!(true));
            }
        }
        Ok(Value::Object(params))
    }

    /// The `record` params, or the error the box would answer.
    pub(crate) fn record_params(options: &RecordOptions) -> Result<Value> {
        let duration = in_range(
            options.duration_s,
            "duration",
            RECORD_DURATION_RANGE_S,
            " seconds",
        )?;
        let mut params = json!({ "duration": duration });
        if let Some(fps) = options.fps {
            params["fps"] = json!(in_range(fps, "fps", RECORD_FPS_RANGE, "")?);
        }
        if let Some(pixels) = max_size(options.max_size)? {
            params["max_size"] = json!(pixels);
        }
        Ok(params)
    }

    /// An older box's refusal of `action` as [`Error::UnsupportedByBox`],
    /// and an older stream's as [`Error::StreamRestartRequired`].
    pub(crate) fn compat(err: Error, action: &str, since: &str) -> Error {
        match unknown_action_compat(err, action, since) {
            Error::Box {
                status: 502,
                message,
            } if message.contains(OLDER_STREAM) => Error::StreamRestartRequired {
                message: message
                    .strip_prefix("Hardware error: ")
                    .unwrap_or(&message)
                    .to_string(),
            },
            other => other,
        }
    }

    fn parse_stopped(resp: CommandResponse) -> Result<bool> {
        let status: WebcamStopped = value_as(resp)?;
        Ok(status.stopped)
    }

    #[derive(serde::Deserialize)]
    struct WebcamStopped {
        #[serde(default)]
        stopped: bool,
    }

    fn parse_url(resp: CommandResponse) -> Result<Option<String>> {
        let status: WebcamStatus = value_as(resp)?;
        Ok(status.url)
    }

    pub(crate) fn start(name: &str) -> Op<WebcamStream> {
        start_with(name, json!({}))
    }

    pub(crate) fn start_as(name: &str, source: &str, started_by: Option<&str>) -> Op<WebcamStream> {
        let mut params = json!({ "source": source });
        if let Some(who) = started_by {
            params["started_by"] = json!(who);
        }
        start_with(name, params)
    }

    fn start_with(name: &str, params: serde_json::Value) -> Op<WebcamStream> {
        Op {
            // Starting ffmpeg/the stream subprocess can take a few seconds.
            req: net_command(
                name,
                ROLE,
                "start",
                params,
                Timeout::After(std::time::Duration::from_secs(30)),
            ),
            parse: value_as::<WebcamStream>,
        }
    }

    #[derive(serde::Deserialize)]
    struct Snapshot {
        jpeg_base64: String,
        #[serde(default)]
        frame: Option<SnapshotFrame>,
    }

    fn parse_snapshot_with_frame(resp: CommandResponse) -> Result<WebcamSnapshot> {
        let snap: Snapshot = value_as(resp)?;
        let jpeg = base64_decode(&snap.jpeg_base64).ok_or_else(|| {
            Error::Decode("snapshot 'jpeg_base64' is not valid base64".to_string())
        })?;
        Ok(WebcamSnapshot {
            jpeg,
            frame: snap.frame,
        })
    }

    fn parse_snapshot(resp: CommandResponse) -> Result<Vec<u8>> {
        parse_snapshot_with_frame(resp).map(|snap| snap.jpeg)
    }

    pub(crate) fn snapshot(name: &str) -> Op<Vec<u8>> {
        Op {
            // The box fetches the frame from its streamer with an 8 s limit.
            req: net_command(
                name,
                ROLE,
                "snapshot",
                json!({}),
                Timeout::After(STREAM_TIMEOUT),
            ),
            parse: parse_snapshot,
        }
    }

    pub(crate) fn snapshot_with(name: &str, params: Value, full_res: bool) -> Op<WebcamSnapshot> {
        let timeout = if full_res {
            FULL_RES_TIMEOUT
        } else {
            STREAM_TIMEOUT
        };
        Op {
            req: net_command(name, ROLE, "snapshot", params, Timeout::After(timeout)),
            parse: parse_snapshot_with_frame,
        }
    }

    /// The box version a still with these params needs.
    pub(crate) fn snapshot_since(params: &Value) -> &'static str {
        if params.as_object().is_some_and(|p| !p.is_empty()) {
            WEBCAM_VIEW_SINCE
        } else {
            ">= 0.47.0"
        }
    }

    /// A box older than 0.70.0 ignores the options and sends the stream's
    /// picture with no description. Returned, it would pass for the still
    /// that was asked for, so it is refused as the CLI refuses it.
    pub(crate) fn check_snapshot(snap: WebcamSnapshot, params: &Value) -> Result<WebcamSnapshot> {
        if snap.frame.is_none() && snapshot_since(params) == WEBCAM_VIEW_SINCE {
            return Err(Error::UnsupportedByBox {
                message: format!(
                    "the snapshot options require box software {WEBCAM_VIEW_SINCE}: the box \
                     ignored them and sent the stream's picture"
                ),
            });
        }
        Ok(snap)
    }

    pub(crate) fn view(name: &str, params: Value) -> Op<WebcamView> {
        Op {
            req: net_command(name, ROLE, "view", params, Timeout::After(STREAM_TIMEOUT)),
            parse: value_as::<WebcamView>,
        }
    }

    #[derive(serde::Deserialize)]
    struct Recording {
        mp4_base64: String,
        video: RecordedVideo,
    }

    fn parse_recording(resp: CommandResponse) -> Result<WebcamRecording> {
        let rec: Recording = value_as(resp)?;
        let mp4 = base64_decode(&rec.mp4_base64).ok_or_else(|| {
            Error::Decode("recording 'mp4_base64' is not valid base64".to_string())
        })?;
        Ok(WebcamRecording {
            mp4,
            video: rec.video,
        })
    }

    pub(crate) fn record(name: &str, params: Value, duration_s: f64) -> Op<WebcamRecording> {
        Op {
            req: net_command(
                name,
                ROLE,
                "record",
                params,
                Timeout::After(Duration::from_secs_f64(duration_s) + RECORD_MARGIN),
            ),
            parse: parse_recording,
        }
    }

    pub(crate) fn stop(name: &str) -> Op<bool> {
        Op {
            req: net_command(name, ROLE, "stop", json!({}), Timeout::Default),
            parse: parse_stopped,
        }
    }

    pub(crate) fn status(name: &str) -> Op<WebcamStatus> {
        Op {
            req: net_command(name, ROLE, "status", json!({}), Timeout::Default),
            parse: value_as::<WebcamStatus>,
        }
    }

    pub(crate) fn status_detail(name: &str) -> Op<WebcamStatus> {
        Op {
            req: net_command(
                name,
                ROLE,
                "status",
                json!({ "detail": true }),
                Timeout::After(DETAIL_TIMEOUT),
            ),
            parse: value_as::<WebcamStatus>,
        }
    }

    pub(crate) fn url(name: &str) -> Op<Option<String>> {
        Op {
            req: net_command(name, ROLE, "url", json!({}), Timeout::Default),
            parse: parse_url,
        }
    }
}

net_handle! {
    /// Handle for a webcam net.
    ///
    /// Stream URLs point at the box host as the client reached it; pass the
    /// URL to any MJPEG viewer (browser, VLC, OpenCV).
    sync: Webcam,
    async: AsyncWebcam,
    methods: {
        /// Start the MJPEG stream (idempotent: reports `already_running`
        /// when a stream is already up).
        fn start() -> WebcamStream = ops::start;
        /// [`Webcam::start`], recording which surface started the stream and
        /// who, as [`WebcamStatus::source`] / `started_by` report back (box
        /// >= 0.47.0; an older box ignores both).
        fn start_as(source: &str, started_by: Option<&str>) -> WebcamStream = ops::start_as;
        /// Stop the stream; returns `false` if none was running.
        fn stop() -> bool = ops::stop;
        /// Current stream state (running, URL, port, device).
        /// [`WebcamStatus::stream`] is always `None` here; see
        /// [`Webcam::status_detail`].
        fn status() -> WebcamStatus = ops::status;
        /// [`Webcam::status`] with [`WebcamStatus::stream`]: the capture
        /// mode, the measured frame rate, the age of the newest frame,
        /// whether the camera is open, and the view. The box asks the
        /// stream three questions for it, so poll [`Webcam::status`] when
        /// only `running` matters.
        ///
        /// `stream` is `None` when no stream runs, on a box older than
        /// 0.70.0, and for a stream started before the box was updated.
        fn status_detail() -> WebcamStatus = ops::status_detail;
        /// Stream URL, or `None` when no stream is running.
        fn url() -> Option<String> = ops::url;
    }
}

// The methods below live outside the macro: each checks its arguments before
// a request is made, and maps an older box's or stream's refusal to a typed
// error.

#[cfg(feature = "blocking")]
impl Webcam<'_> {
    /// Capture one JPEG frame from the running stream and return its bytes.
    /// Start the stream first; the box refuses a snapshot with none running.
    ///
    /// Requires box software >= 0.47.0; older boxes fail with
    /// [`crate::Error::UnsupportedByBox`].
    pub fn snapshot(&self) -> crate::error::Result<Vec<u8>> {
        self.client
            .run(ops::snapshot(&self.name))
            .map_err(|e| crate::wire::unknown_action_compat(e, "snapshot", ">= 0.47.0"))
    }

    /// Capture one JPEG still with [`SnapshotOptions`], and what it shows.
    /// With default options this is [`Webcam::snapshot`] plus the
    /// description.
    ///
    /// The options need box software >= 0.70.0. An older box ignores them
    /// and sends the stream's own picture, so this fails with
    /// [`crate::Error::UnsupportedByBox`] instead of returning it. A stream
    /// started before the box was updated fails with
    /// [`crate::Error::StreamRestartRequired`]. Options the box would refuse
    /// fail with [`crate::Error::InvalidArgument`] before any request.
    pub fn snapshot_with(&self, options: &SnapshotOptions) -> crate::error::Result<WebcamSnapshot> {
        let params = ops::snapshot_params(options)?;
        let since = ops::snapshot_since(&params);
        let snap = self
            .client
            .run(ops::snapshot_with(
                &self.name,
                params.clone(),
                options.full_res,
            ))
            .map_err(|e| ops::compat(e, "snapshot", since))?;
        ops::check_snapshot(snap, &params)
    }

    /// The stream's zoom, pan and orientation.
    ///
    /// Requires box software >= 0.70.0 ([`crate::Error::UnsupportedByBox`]
    /// otherwise) and a stream started on it
    /// ([`crate::Error::StreamRestartRequired`] otherwise).
    pub fn view(&self) -> crate::error::Result<WebcamView> {
        self.client
            .run(ops::view(&self.name, serde_json::json!({})))
            .map_err(|e| ops::compat(e, "view", WEBCAM_VIEW_SINCE))
    }

    /// Change the stream's view in one checked step, and return the view
    /// that resulted. [`WebcamView::clamped`] names any value that was
    /// pulled into range. A [`ViewChange`] with nothing set reads the view.
    ///
    /// The same box and stream requirements as [`Webcam::view`]. A change
    /// the box would refuse fails with [`crate::Error::InvalidArgument`]
    /// before any request.
    pub fn set_view(&self, change: &ViewChange) -> crate::error::Result<WebcamView> {
        let params = ops::view_params(change)?;
        self.client
            .run(ops::view(&self.name, params))
            .map_err(|e| ops::compat(e, "view", WEBCAM_VIEW_SINCE))
    }

    /// Record a short MP4 video of what the running stream shows, with its
    /// zoom, pan and orientation. Returns when the recording is over, after
    /// [`RecordOptions::duration_s`].
    ///
    /// A stream makes one recording at a time; the box refuses a second at
    /// once. Check [`RecordedVideo::truncated`]: the box stops a recording
    /// at [`RECORD_MAX_BYTES`]. The same box and stream requirements as
    /// [`Webcam::view`]; options the box would refuse fail with
    /// [`crate::Error::InvalidArgument`] before any request.
    pub fn record(&self, options: &RecordOptions) -> crate::error::Result<WebcamRecording> {
        let params = ops::record_params(options)?;
        self.client
            .run(ops::record(&self.name, params, options.duration_s))
            .map_err(|e| ops::compat(e, "record", WEBCAM_VIEW_SINCE))
    }
}

#[cfg(feature = "async")]
impl AsyncWebcam<'_> {
    /// See [`Webcam::snapshot`].
    pub async fn snapshot(&self) -> crate::error::Result<Vec<u8>> {
        self.client
            .run(ops::snapshot(&self.name))
            .await
            .map_err(|e| crate::wire::unknown_action_compat(e, "snapshot", ">= 0.47.0"))
    }

    /// See [`Webcam::snapshot_with`].
    pub async fn snapshot_with(
        &self,
        options: &SnapshotOptions,
    ) -> crate::error::Result<WebcamSnapshot> {
        let params = ops::snapshot_params(options)?;
        let since = ops::snapshot_since(&params);
        let snap = self
            .client
            .run(ops::snapshot_with(
                &self.name,
                params.clone(),
                options.full_res,
            ))
            .await
            .map_err(|e| ops::compat(e, "snapshot", since))?;
        ops::check_snapshot(snap, &params)
    }

    /// See [`Webcam::view`].
    pub async fn view(&self) -> crate::error::Result<WebcamView> {
        self.client
            .run(ops::view(&self.name, serde_json::json!({})))
            .await
            .map_err(|e| ops::compat(e, "view", WEBCAM_VIEW_SINCE))
    }

    /// See [`Webcam::set_view`].
    pub async fn set_view(&self, change: &ViewChange) -> crate::error::Result<WebcamView> {
        let params = ops::view_params(change)?;
        self.client
            .run(ops::view(&self.name, params))
            .await
            .map_err(|e| ops::compat(e, "view", WEBCAM_VIEW_SINCE))
    }

    /// See [`Webcam::record`].
    pub async fn record(&self, options: &RecordOptions) -> crate::error::Result<WebcamRecording> {
        let params = ops::record_params(options)?;
        self.client
            .run(ops::record(&self.name, params, options.duration_s))
            .await
            .map_err(|e| ops::compat(e, "record", WEBCAM_VIEW_SINCE))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::ops::{record_params, snapshot_params, view_params};
    use super::*;
    use crate::Error;

    fn refused(result: crate::Result<serde_json::Value>) -> String {
        match result {
            Err(Error::InvalidArgument(message)) => message,
            other => panic!("expected InvalidArgument, got {other:?}"),
        }
    }

    #[test]
    fn view_params_send_only_what_is_set() {
        assert_eq!(view_params(&ViewChange::default()).unwrap(), json!({}));
        let change = ViewChange {
            zoom: Some(9.0), // out of range: the box clamps, and says so
            x: Some(0.6),
            dy: Some(-0.25),
            rotate: Some(Rotation::Deg270),
            flip_h: Some(false),
            reset: true,
            ..ViewChange::default()
        };
        assert_eq!(
            view_params(&change).unwrap(),
            json!({"zoom": 9.0, "x": 0.6, "dy": -0.25, "rotate": 270,
                   "flip_h": false, "reset": true})
        );
    }

    #[test]
    fn view_params_refuse_what_the_box_refuses() {
        let both = |change: ViewChange| refused(view_params(&change));
        assert_eq!(
            both(ViewChange {
                zoom: Some(2.0),
                zoom_by: Some(2.0),
                ..Default::default()
            }),
            "give zoom or zoom_by, not both"
        );
        assert_eq!(
            both(ViewChange {
                y: Some(0.5),
                dy: Some(0.1),
                ..Default::default()
            }),
            "give y or dy, not both"
        );
        assert_eq!(
            both(ViewChange {
                region: Some(WebcamRegion::full()),
                zoom: Some(2.0),
                dx: Some(0.1),
                ..Default::default()
            }),
            "region sets the zoom and the center; leave out zoom, dx"
        );
        assert_eq!(
            both(ViewChange {
                zoom_by: Some(0.0),
                ..Default::default()
            }),
            "zoom_by must be greater than 0"
        );
        assert_eq!(
            both(ViewChange {
                x: Some(f64::NAN),
                ..Default::default()
            }),
            "x must be a finite number"
        );
        assert_eq!(
            both(ViewChange {
                zoom: Some(f64::INFINITY),
                ..Default::default()
            }),
            "zoom must be a finite number"
        );
    }

    #[test]
    fn regions_are_checked_after_the_box_pulls_them_in() {
        // Corners outside the picture are pulled to its edge, as the box does,
        // and the values go out as given.
        let wide = ViewChange {
            region: Some(WebcamRegion::new(-0.5, 0.2, 1.5, 0.4)),
            ..Default::default()
        };
        assert_eq!(
            view_params(&wide).unwrap(),
            json!({"region": [-0.5, 0.2, 1.5, 0.4]})
        );
        // Both corners past the right edge: empty once pulled in.
        let empty = ViewChange {
            region: Some(WebcamRegion::new(1.2, 0.0, 1.5, 1.0)),
            ..Default::default()
        };
        assert!(refused(view_params(&empty)).starts_with("region is empty"));
        let nan = SnapshotOptions {
            region: Some(WebcamRegion::new(0.0, 0.0, f64::NAN, 1.0)),
            ..Default::default()
        };
        assert_eq!(
            refused(snapshot_params(&nan)),
            "region must be a finite number"
        );
    }

    #[test]
    fn snapshot_params_match_the_box() {
        assert_eq!(
            snapshot_params(&SnapshotOptions::default()).unwrap(),
            json!({})
        );
        let options = SnapshotOptions {
            center: Some((0.25, 0.75)),
            zoom: Some(32.0),
            max_size: Some(16),
            grid: true,
            fresh: true,
            full_res: true,
            ..Default::default()
        };
        assert_eq!(
            snapshot_params(&options).unwrap(),
            json!({"center": [0.25, 0.75], "zoom": 32.0, "max_size": 16,
                   "grid": true, "fresh": true, "full_res": true})
        );
        let refuse = |options: SnapshotOptions| refused(snapshot_params(&options));
        assert_eq!(
            refuse(SnapshotOptions {
                zoom: Some(2.0),
                ..Default::default()
            }),
            "a still about a point needs a center (x, y) and a zoom"
        );
        assert_eq!(
            refuse(SnapshotOptions {
                region: Some(WebcamRegion::full()),
                center: Some((0.5, 0.5)),
                ..Default::default()
            }),
            "give a region, or a center and a zoom, not both"
        );
        assert_eq!(
            refuse(SnapshotOptions {
                center: Some((0.5, 0.5)),
                zoom: Some(32.5),
                ..Default::default()
            }),
            "zoom must be from 1 to 32"
        );
        assert_eq!(
            refuse(SnapshotOptions {
                center: Some((0.5, 0.5)),
                zoom: Some(0.9),
                ..Default::default()
            }),
            "zoom must be from 1 to 32"
        );
        assert_eq!(
            refuse(SnapshotOptions {
                center: Some((f64::NAN, 0.5)),
                zoom: Some(2.0),
                ..Default::default()
            }),
            "center x must be a finite number"
        );
        assert_eq!(
            refuse(SnapshotOptions {
                max_size: Some(15),
                ..Default::default()
            }),
            "max_size must be a whole number of pixels, 16 or more"
        );
    }

    #[test]
    fn record_params_match_the_box_limits() {
        assert_eq!(
            record_params(&RecordOptions::default()).unwrap(),
            json!({"duration": 5.0})
        );
        for edge in [0.5, 60.0] {
            assert_eq!(
                record_params(&RecordOptions::new(edge)).unwrap(),
                json!({"duration": edge})
            );
        }
        let full = RecordOptions {
            duration_s: 2.0,
            fps: Some(60.0),
            max_size: Some(1280),
        };
        assert_eq!(
            record_params(&full).unwrap(),
            json!({"duration": 2.0, "fps": 60.0, "max_size": 1280})
        );
        for bad in [0.49, 60.01, f64::NAN, f64::INFINITY] {
            let message = refused(record_params(&RecordOptions::new(bad)));
            assert!(message.starts_with("duration must be"), "{bad}: {message}");
        }
        assert_eq!(
            refused(record_params(&RecordOptions {
                fps: Some(0.5),
                ..RecordOptions::new(1.0)
            })),
            "fps must be from 1 to 60"
        );
        assert_eq!(
            refused(record_params(&RecordOptions {
                max_size: Some(8),
                ..RecordOptions::new(1.0)
            })),
            "max_size must be a whole number of pixels, 16 or more"
        );
    }

    #[test]
    fn rotation_degrees() {
        let all = [
            Rotation::Deg0,
            Rotation::Deg90,
            Rotation::Deg180,
            Rotation::Deg270,
        ];
        assert_eq!(all.map(Rotation::degrees), [0, 90, 180, 270]);
    }
}
