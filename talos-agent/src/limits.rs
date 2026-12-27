//! Position limits for joint commands, taken from the robot's URDF.
//!
//! Commands are refused, never clamped. Anything that leaves a joint's range
//! in doubt (no URDF, a broken one, unusable limits) refuses too.

use std::collections::HashMap;

use talos_common::protocol::types::{DynValue, JointInfo, JointType};
use talos_common::urdf::extract_joints;

/// Where `robot_state_publisher` latches the URDF.
pub const URDF_TOPIC: &str = "/robot_description";

/// What the latest URDF says about each joint.
#[derive(Debug, Default)]
pub enum CommandLimits {
    #[default]
    NoUrdf,
    /// The latest URDF was unusable. Earlier limits are dropped: they may no
    /// longer describe the robot.
    BadUrdf(String),
    Joints(HashMap<String, JointInfo>),
}

impl CommandLimits {
    /// Read a converted `std_msgs/String` holding URDF XML.
    pub fn from_message(data: &DynValue) -> Self {
        let Some(xml) = data.as_str() else {
            return Self::BadUrdf("message is not a std_msgs/msg/String".into());
        };
        let joints = match extract_joints(xml) {
            Ok(joints) => joints,
            Err(e) => return Self::BadUrdf(e.to_string()),
        };
        let mut by_name = HashMap::new();
        for joint in joints {
            if let Some(twin) = by_name.insert(joint.name.clone(), joint) {
                return Self::BadUrdf(format!("joint '{}' is defined twice", twin.name));
            }
        }
        Self::Joints(by_name)
    }

    /// Check a whole command. The error names every joint that fails, so the
    /// caller must publish all of `positions` or none.
    pub fn check<'a>(
        &self,
        positions: impl IntoIterator<Item = (&'a str, f64)>,
    ) -> Result<(), String> {
        let joints = match self {
            Self::NoUrdf => {
                return Err(format!(
                    "no URDF received on {URDF_TOPIC} yet; joint limits are unknown, so commands \
                     are refused (the agent must subscribe it with qos = \"transient_local\")"
                ));
            }
            Self::BadUrdf(e) => {
                return Err(format!(
                    "the latest URDF on {URDF_TOPIC} is unusable, so commands are refused: {e}"
                ));
            }
            Self::Joints(joints) => joints,
        };
        let mut errors: Vec<String> = positions
            .into_iter()
            .filter_map(|(name, position)| check_joint(joints.get(name), name, position).err())
            .collect();
        if errors.is_empty() {
            return Ok(());
        }
        errors.sort();
        Err(errors.join("; "))
    }
}

fn check_joint(joint: Option<&JointInfo>, name: &str, position: f64) -> Result<(), String> {
    let Some(joint) = joint else {
        return Err(format!(
            "joint '{name}': not a movable joint in the URDF, position {position} refused"
        ));
    };
    let range = match joint.joint_type {
        JointType::Continuous => None,
        JointType::Revolute | JointType::Prismatic => match &joint.limits {
            // Omitted bounds parse as 0, or as infinity from URDF 1.2 on.
            Some(l) if l.lower.is_finite() && l.upper.is_finite() && l.lower < l.upper => {
                Some((l.lower, l.upper))
            }
            _ => {
                return Err(format!(
                    "joint '{name}': no usable position limits in the URDF, position {position} refused"
                ));
            }
        },
        // One number is not a position for these.
        JointType::Fixed | JointType::Floating | JointType::Planar => {
            return Err(format!(
                "joint '{name}': {:?} joints can't be commanded, position {position} refused",
                joint.joint_type
            ));
        }
    };
    let allowed = range.map_or("any finite value".to_string(), |(lower, upper)| {
        format!("[{lower}, {upper}]")
    });
    if !position.is_finite() {
        return Err(format!(
            "joint '{name}': position {position} is not finite (allowed: {allowed})"
        ));
    }
    match range {
        Some((lower, upper)) if !(lower..=upper).contains(&position) => Err(format!(
            "joint '{name}': position {position} is outside {allowed}"
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joint(name: &str, kind: &str, limit: &str) -> String {
        format!(
            "<joint name='{name}' type='{kind}'><parent link='base'/><child link='tip'/>{limit}</joint>"
        )
    }

    fn limits(joints: &[String]) -> CommandLimits {
        limits_for("1.0", joints)
    }

    fn limits_for(version: &str, joints: &[String]) -> CommandLimits {
        CommandLimits::from_message(&DynValue::String(format!(
            "<robot name='r' version='{version}'><link name='base'/><link name='tip'/>{}</robot>",
            joints.concat()
        )))
    }

    fn arm() -> CommandLimits {
        limits(&[
            joint(
                "elbow",
                "revolute",
                "<limit lower='-1.5' upper='2.5' effort='1' velocity='1'/>",
            ),
            joint(
                "slide",
                "prismatic",
                "<limit lower='0' upper='0.3' effort='1' velocity='1'/>",
            ),
            joint("wheel", "continuous", ""),
            joint("mount", "fixed", ""),
        ])
    }

    #[track_caller]
    fn refused(limits: &CommandLimits, joint: &str, position: f64, needles: &[&str]) {
        let err = limits.check([(joint, position)]).unwrap_err();
        for needle in needles {
            assert!(err.contains(needle), "{err:?} lacks {needle:?}");
        }
    }

    #[test]
    fn positions_outside_the_range_are_refused() {
        let arm = arm();
        refused(&arm, "elbow", -1.51, &["'elbow'", "-1.51", "[-1.5, 2.5]"]);
        refused(&arm, "elbow", 2.51, &["'elbow'", "2.51", "[-1.5, 2.5]"]);
        refused(&arm, "elbow", 2.5_f64.next_up(), &["[-1.5, 2.5]"]);
        refused(&arm, "slide", -0.1, &["'slide'", "-0.1", "[0, 0.3]"]);
    }

    #[test]
    fn positions_inside_or_on_the_limit_pass() {
        for position in [-1.5, 0.0, 2.5] {
            arm().check([("elbow", position)]).unwrap();
        }
        arm().check([("slide", 0.0), ("slide", 0.3)]).unwrap();
    }

    #[test]
    fn non_finite_positions_are_always_refused() {
        for position in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            refused(&arm(), "elbow", position, &["'elbow'", "[-1.5, 2.5]"]);
            refused(&arm(), "wheel", position, &["'wheel'", "not finite"]);
        }
    }

    #[test]
    fn unknown_and_fixed_joints_are_refused() {
        refused(&arm(), "nope", 0.0, &["'nope'", "not a movable joint"]);
        refused(&arm(), "mount", 0.0, &["'mount'", "not a movable joint"]);
    }

    #[test]
    fn continuous_joints_take_any_finite_position() {
        for position in [-1e6, 0.0, 1e6] {
            arm().check([("wheel", position)]).unwrap();
        }
    }

    #[test]
    fn joints_without_usable_limits_are_refused() {
        for kind in ["revolute", "prismatic"] {
            for limit in [
                "",
                "<limit effort='5' velocity='1'/>",
                "<limit lower='1' upper='-1' effort='5' velocity='1'/>",
                "<limit lower='-inf' upper='inf' effort='5' velocity='1'/>",
                "<limit lower='NaN' upper='1' effort='5' velocity='1'/>",
            ] {
                let limits = limits(&[joint("j", kind, limit)]);
                refused(&limits, "j", 0.0, &["'j'", "no usable position limits"]);
                // From URDF 1.2 on, omitted limits default to infinity and the
                // parser rejects some of these itself.
                let limits = limits_for("1.2", &[joint("j", kind, limit)]);
                assert!(limits.check([("j", 0.0)]).is_err(), "{kind} {limit}");
            }
        }
        for kind in ["floating", "planar"] {
            let limits = limits(&[joint("j", kind, "")]);
            refused(&limits, "j", 0.0, &["'j'", "can't be commanded"]);
        }
    }

    #[test]
    fn no_or_broken_urdf_refuses_everything() {
        refused(&CommandLimits::default(), "elbow", 0.0, &["no URDF"]);
        for data in [
            DynValue::String(String::new()),
            DynValue::String("<robot".into()),
            DynValue::Bool(true),
        ] {
            let limits = CommandLimits::from_message(&data);
            refused(&limits, "elbow", 0.0, &["unusable"]);
        }
        let twice = joint(
            "j",
            "revolute",
            "<limit lower='-1' upper='1' effort='1' velocity='1'/>",
        );
        refused(
            &limits(&[twice.clone(), twice]),
            "j",
            0.0,
            &["'j'", "twice"],
        );
    }

    #[test]
    fn one_bad_joint_refuses_the_whole_pose() {
        let err = arm()
            .check([("wheel", 1.0), ("slide", 9.0), ("elbow", f64::NAN)])
            .unwrap_err();
        assert!(err.contains("'slide'") && err.contains("'elbow'"), "{err}");
        assert!(!err.contains("'wheel'"), "{err}");
        arm().check([("wheel", 1.0), ("slide", 0.1)]).unwrap();
    }
}
