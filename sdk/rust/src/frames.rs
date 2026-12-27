//! Coordinate frames: where the parts of this subsystem are relative to each
//! other. R2Kernel joins them with the frames of the other subsystems.
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value as JsonValue};

use crate::control::control_reply_refusal;
use crate::error::{Error, Result};
use crate::library::clock_now_ns;
use crate::runtime::Runtime;
use crate::sync::lock;

/// Position and orientation of the frame `child` in the frame `parent`. The
/// names are local to the subsystem.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct FrameTransform {
    /// The frame that `translation` is measured in.
    pub parent: String,
    /// The frame that is placed.
    pub child: String,
    /// In metres.
    pub translation: [f64; 3],
    /// A unit quaternion in the order x, y, z, w.
    pub rotation_xyzw: [f64; 4],
    /// 0 stands for the time of the report.
    pub observed_at_sync_ns: i64,
    /// The transform never changes.
    pub is_fixed: bool,
    /// After this time without a report a moving transform is not used any more.
    pub stale_after: Duration,
}

impl FrameTransform {
    /// A moving transform, observed now and usable for three seconds.
    pub fn new(parent: impl Into<String>, child: impl Into<String>, translation: [f64; 3], rotation_xyzw: [f64; 4]) -> Self {
        Self {
            parent: parent.into(), child: child.into(), translation, rotation_xyzw,
            observed_at_sync_ns: 0, is_fixed: false, stale_after: Duration::from_secs(3),
        }
    }

    /// Says that the transform never changes.
    pub fn fixed(mut self) -> Self {
        self.is_fixed = true;
        self
    }

    /// Sets when the transform was observed.
    pub fn observed_at(mut self, sync_ns: i64) -> Self {
        self.observed_at_sync_ns = sync_ns;
        self
    }

    /// Sets how long the transform may be used without a new report.
    pub fn stale_after(mut self, duration: Duration) -> Self {
        self.stale_after = duration;
        self
    }

    /// Checks the values and normalizes the rotation.
    fn checked(mut self) -> Result<Self> {
        let refuse = |message: &str| Err(Error::Contract(message.into()));
        self.parent = self.parent.trim().to_string();
        self.child = self.child.trim().to_string();
        if self.parent.is_empty() || self.child.is_empty() || self.parent == self.child {
            return refuse("parent_frame and child_frame must be distinct non-empty names");
        }
        if !self.translation.iter().all(|value| value.is_finite()) {
            return refuse("translation must contain finite numbers");
        }
        if !self.rotation_xyzw.iter().all(|value| value.is_finite()) {
            return refuse("rotation_xyzw must contain finite numbers");
        }
        let norm = self.rotation_xyzw.iter().map(|value| value * value).sum::<f64>().sqrt();
        if norm < 1e-9 {
            return refuse("rotation_xyzw must be a non-zero quaternion");
        }
        self.rotation_xyzw = self.rotation_xyzw.map(|value| value / norm);
        if !self.is_fixed && self.stale_after.as_millis() == 0 {
            return refuse("stale_after_ms must be positive for dynamic transforms");
        }
        if self.observed_at_sync_ns == 0 {
            self.observed_at_sync_ns = clock_now_ns();
        }
        Ok(self)
    }

    fn to_wire(&self) -> JsonValue {
        json!({
            "parent_frame": self.parent, "child_frame": self.child, "translation": self.translation,
            "rotation_xyzw": self.rotation_xyzw, "observed_at_sync_ns": self.observed_at_sync_ns,
            "static": self.is_fixed,
            "stale_after_ms": if self.is_fixed { 0 } else { u64::try_from(self.stale_after.as_millis()).unwrap_or(u64::MAX) },
        })
    }
}

/// The way from one frame of the robot to another.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct FrameLookup {
    /// The frame that is placed.
    pub source_frame: String,
    /// The frame that `translation` is measured in.
    pub target_frame: String,
    /// In metres.
    pub translation: [f64; 3],
    /// A unit quaternion in the order x, y, z, w.
    pub rotation_xyzw: [f64; 4],
    /// Every frame between them, both included.
    pub path: Vec<String>,
}

/// The transforms this subsystem reported, by child frame.
#[derive(Default)]
pub(crate) struct Frames(Mutex<BTreeMap<String, FrameTransform>>);

impl Frames {
    pub fn all(&self) -> Vec<FrameTransform> {
        lock(&self.0).values().cloned().collect()
    }

    /// The part of the status that restores them after Control restarted.
    pub fn status(&self) -> JsonValue {
        json!({"transforms": lock(&self.0).values().map(FrameTransform::to_wire).collect::<Vec<_>>()})
    }
}

impl Runtime {
    pub(crate) fn set_frame_transform(&self, transform: FrameTransform) -> Result<()> {
        let transform = transform.checked()?;
        let (child, wire) = (transform.child.clone(), transform.to_wire());
        lock(&self.frames.0).insert(child.clone(), transform);
        self.report_frame(&child, Some(wire));
        Ok(())
    }

    pub(crate) fn clear_frame_transform(&self, child: &str) -> bool {
        let child = child.trim();
        let removed = lock(&self.frames.0).remove(child).is_some();
        if removed {
            self.report_frame(child, None);
        }
        removed
    }

    fn report_frame(&self, child: &str, transform: Option<JsonValue>) {
        let mut request = json!({
            "cmd": "update_frame_transform", "subsystem": self.name, "session_id": self.orch.session_id(), "child_frame": child,
        });
        match transform {
            Some(transform) => request["transform"] = transform,
            None => request["remove"] = json!(true),
        }
        if let Err(error) = self.orch.post(&request, Duration::from_millis(250)) {
            // The next heartbeat carries all of them.
            self.log.debug("Lifecycle", format!("Frame transform update deferred to heartbeat: {error}"));
        }
    }

    pub(crate) fn lookup_frame_transform(&self, source: &str, target: &str) -> Result<FrameLookup> {
        let (source, target) = (source.trim(), target.trim());
        if source.is_empty() || target.is_empty() {
            return Err(Error::Contract("source_frame and target_frame are required".into()));
        }
        let reply = self.orch.exchange_json(&json!({"cmd": "frame_lookup", "source": source, "target": target}), 1.0)?;
        control_reply_refusal(&reply, "frame lookup")?;
        read_lookup(&reply).ok_or_else(|| Error::Runtime(format!("Control sent a malformed frame lookup: {reply}")))
    }
}

fn read_lookup(reply: &JsonValue) -> Option<FrameLookup> {
    fn numbers<const N: usize>(value: &JsonValue) -> Option<[f64; N]> {
        value.as_array()?.iter().map(JsonValue::as_f64).collect::<Option<Vec<_>>>()?.try_into().ok()
    }
    let text = |value: &JsonValue| value.as_str().map(str::to_string);
    Some(FrameLookup {
        source_frame: text(&reply["source_frame"])?,
        target_frame: text(&reply["target_frame"])?,
        translation: numbers(&reply["translation"])?,
        rotation_xyzw: numbers(&reply["rotation_xyzw"])?,
        path: reply["path"].as_array()?.iter().map(text).collect::<Option<_>>()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transforms_are_checked_like_in_python() {
        let transform = |parent: &str, child: &str, x: f64, w: f64| {
            FrameTransform::new(parent, child, [x, 0.0, 0.0], [0.0, 0.0, 0.0, w])
        };
        for (transform, text) in [
            (transform(" ", "lidar", 0.0, 1.0), "parent_frame and child_frame must be distinct non-empty names"),
            (transform("lidar ", "lidar", 0.0, 1.0), "parent_frame and child_frame must be distinct non-empty names"),
            (transform("base", "lidar", f64::NAN, 1.0), "translation must contain finite numbers"),
            (transform("base", "lidar", 0.0, f64::INFINITY), "rotation_xyzw must contain finite numbers"),
            (transform("base", "lidar", 0.0, 1e-10), "rotation_xyzw must be a non-zero quaternion"),
            (transform("base", "lidar", 0.0, 1.0).stale_after(Duration::from_micros(10)),
                "stale_after_ms must be positive for dynamic transforms"),
        ] {
            assert!(transform.checked().unwrap_err().to_string().contains(text), "{text}");
        }
        let moving = transform("base", " lidar", 1.0, 4.0).observed_at(5).checked().unwrap();
        assert_eq!(moving.to_wire(), json!({"parent_frame": "base", "child_frame": "lidar", "translation": [1.0, 0.0, 0.0],
            "rotation_xyzw": [0.0, 0.0, 0.0, 1.0], "observed_at_sync_ns": 5, "static": false, "stale_after_ms": 3000}));
        let fixed = transform("base", "lidar", 1.0, 1.0).fixed().stale_after(Duration::ZERO).checked().unwrap();
        assert_eq!((&fixed.to_wire()["static"], &fixed.to_wire()["stale_after_ms"]), (&json!(true), &json!(0)));
        assert!(fixed.observed_at_sync_ns > 0);
    }
}
