//! The disk floors set at run time (`slot min-free-disk`).
//!
//! A job waits while the filesystem it builds on has less free space than
//! the build floor, or the light floor for a job that compiled nothing in
//! its last [`crate::admission::LIGHT_RUNS`] runs ([`crate::admission`]).
//! `slot serve --min-free-disk` and `--min-free-disk-light` give them at
//! the start; `slot min-free-disk` replaces either on the running daemon,
//! kept in `limits.json`, and the daemon reads the floor in force at every
//! admission decision and eviction look, so a change needs no reload.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::admission::{LIGHT_RUNS, Limits, gb};
use crate::evict::gb_bytes;

/// The largest floor `slot min-free-disk` accepts, GB.
pub const MAX_GB: f64 = 100_000.0;

/// Why `gb` is refused as the floor named `what` (`the disk floor`, `the
/// light disk floor`); `None` when it is a number from 0 to [`MAX_GB`].
fn refused_as(what: &str, gb: f64) -> Option<String> {
    if !gb.is_finite() || gb < 0.0 {
        return Some(format!(
            "slot: {what} must be a number of GB from 0 (off) to {MAX_GB}, not {gb}"
        ));
    }
    if gb > MAX_GB {
        return Some(format!(
            "slot: {what} {gb} GB is over the most, {MAX_GB} GB"
        ));
    }
    None
}

/// Why `gb` is refused as a disk floor; `None` when it is a number from 0
/// to [`MAX_GB`]. `limits.json` drops a value refused here.
pub fn refused(gb: f64) -> Option<String> {
    refused_as("the disk floor", gb)
}

/// The floors set with `slot min-free-disk`, GB, as `limits.json` keeps
/// them; `None` = the serve option.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Set {
    /// The build floor; 0 turns the disk hold off.
    pub min_free_disk_gb: Option<f64>,
    /// The light floor.
    pub min_free_disk_light_gb: Option<f64>,
}

impl Set {
    /// The admission limits in force over the serve options `option`: a
    /// floor set here replaces its option. With no light floor set here and
    /// `--min-free-disk-light` left at the value of `--min-free-disk`, the
    /// light floor follows the build floor in force. The light floor is at
    /// most the build floor; the memory floor is `option`'s.
    pub fn in_force(self, option: Limits) -> Limits {
        let build = self.min_free_disk_gb.map_or(option.min_free_disk, gb_bytes);
        let light = self.light_wanted(option, build);
        Limits {
            min_free_disk: build,
            min_free_disk_light: light.min(build),
            ..option
        }
    }

    /// The light floor before it is held to the build floor `build`.
    fn light_wanted(self, option: Limits, build: u64) -> u64 {
        match self.min_free_disk_light_gb {
            Some(g) => gb_bytes(g),
            None if option.min_free_disk_light == option.min_free_disk => build,
            None => option.min_free_disk_light,
        }
    }

    /// The floors after `req`, a checked request: a field it names is set
    /// or forgotten, the other kept.
    #[must_use]
    pub fn apply(self, req: Request) -> Self {
        Self {
            min_free_disk_gb: req.min_free_disk_gb.unwrap_or(self.min_free_disk_gb),
            min_free_disk_light_gb: req
                .min_free_disk_light_gb
                .unwrap_or(self.min_free_disk_light_gb),
        }
    }
}

/// Body of `PUT /api/min-free-disk`. A field that is absent leaves its
/// floor as it is; at least one must be named, so an empty body changes
/// nothing.
#[allow(
    clippy::option_option,
    reason = "absent leaves a floor, `null` forgets it, a value sets it"
)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// The build floor, GB, 0 = the disk hold off; `null` forgets it and
    /// `--min-free-disk` applies again.
    #[serde(
        default,
        deserialize_with = "named",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_free_disk_gb: Option<Option<f64>>,
    /// The light floor, GB; `null` forgets it and `--min-free-disk-light`
    /// applies again.
    #[serde(
        default,
        deserialize_with = "named",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_free_disk_light_gb: Option<Option<f64>>,
}

/// A field that is present: `Some(None)` for `null`, so it differs from an
/// absent field (`None`, by `default`).
#[allow(clippy::option_option, reason = "the type of a field of Request")]
fn named<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<f64>>, D::Error> {
    Option::deserialize(d).map(Some)
}

impl Request {
    /// The request `slot min-free-disk [GB|default] [--light GB|default]`
    /// makes; `None` without arguments (it only reads). `default` forgets
    /// the build floor and, unless `--light` names one, the light floor.
    pub fn of(floor: Option<Setting>, light: Option<Setting>) -> Option<Self> {
        let light = match (floor, light) {
            (_, Some(l)) => Some(l.value()),
            (Some(Setting::Default), None) => Some(None),
            _ => None,
        };
        let r = Self {
            min_free_disk_gb: floor.map(Setting::value),
            min_free_disk_light_gb: light,
        };
        (r != Self::default()).then_some(r)
    }

    /// The request when its values are accepted, or why it is refused.
    pub fn checked(self) -> Result<Self, String> {
        if self.min_free_disk_gb.is_none() && self.min_free_disk_light_gb.is_none() {
            return Err("slot: name `min_free_disk_gb`, `min_free_disk_light_gb` or both".into());
        }
        if let Some(why) = self.min_free_disk_gb.flatten().and_then(refused) {
            return Err(why);
        }
        if let Some(why) = self
            .min_free_disk_light_gb
            .flatten()
            .and_then(|g| refused_as("the light disk floor", g))
        {
            return Err(why);
        }
        Ok(self)
    }
}

/// Answer of `GET` and `PUT /api/min-free-disk`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct View {
    /// The build floor set with `slot min-free-disk`, GB; `None` =
    /// `--min-free-disk`.
    #[serde(default)]
    pub min_free_disk_gb: Option<f64>,
    /// The light floor set with `slot min-free-disk --light`, GB; `None` =
    /// `--min-free-disk-light`.
    #[serde(default)]
    pub min_free_disk_light_gb: Option<f64>,
    /// `--min-free-disk`, bytes.
    #[serde(default)]
    pub option: u64,
    /// `--min-free-disk-light`, bytes (the value of `--min-free-disk` when
    /// it was not given).
    #[serde(default)]
    pub option_light: u64,
    /// The build floor in force, bytes; 0 = the disk hold is off.
    #[serde(default)]
    pub floor: u64,
    /// The light floor in force, bytes, at most `floor`.
    #[serde(default)]
    pub light_floor: u64,
}

impl View {
    /// The view of the floors `set` over the serve options `option`.
    pub fn of(set: Set, option: Limits) -> Self {
        let force = set.in_force(option);
        Self {
            min_free_disk_gb: set.min_free_disk_gb,
            min_free_disk_light_gb: set.min_free_disk_light_gb,
            option: option.min_free_disk,
            option_light: option.min_free_disk_light,
            floor: force.min_free_disk,
            light_floor: force.min_free_disk_light,
        }
    }

    /// `slot min-free-disk`: the floors in force and where each comes from.
    pub fn render(&self) -> String {
        let from = match self.min_free_disk_gb {
            Some(_) => format!(
                "set with `slot min-free-disk`; `--min-free-disk` is {}",
                gb(self.option)
            ),
            None => "`--min-free-disk`".to_string(),
        };
        if self.floor == 0 {
            return format!("the disk hold is off: jobs start on any free space ({from})\n");
        }
        let mut out = format!("builds wait below {} free ({from})\n", gb(self.floor));
        let (wanted, light_from) = match self.min_free_disk_light_gb {
            Some(g) => (
                gb_bytes(g),
                format!(
                    "set with `slot min-free-disk --light`; `--min-free-disk-light` is {}",
                    gb(self.option_light)
                ),
            ),
            None if self.option_light == self.option => (self.floor, "the build floor".to_string()),
            None => (self.option_light, "`--min-free-disk-light`".to_string()),
        };
        let capped = if wanted > self.floor {
            "; at most the build floor"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "a job with no compile in its last {LIGHT_RUNS} runs waits below {} free \
             ({light_from}{capped})",
            gb(self.light_floor)
        );
        out
    }
}

/// The argument of `slot min-free-disk` and of its `--light`: a number of
/// GB, or `default`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Setting {
    /// Forget the floor: the serve option applies again.
    Default,
    /// The floor, GB; 0 turns it off.
    At(f64),
}

impl Setting {
    /// The value `limits.json` and the API carry.
    pub fn value(self) -> Option<f64> {
        match self {
            Self::Default => None,
            Self::At(gb) => Some(gb),
        }
    }
}

impl std::str::FromStr for Setting {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        if s == "default" {
            return Ok(Self::Default);
        }
        let Ok(gb) = s.parse::<f64>() else {
            return Err(format!(
                "`{s}` is not a number of GB: give one from 0 (off) to {MAX_GB}, or `default`"
            ));
        };
        match refused(gb) {
            Some(why) => Err(why.trim_start_matches("slot: ").to_string()),
            None => Ok(Self::At(gb)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::{GB, Limits};

    fn option(build: u64, light: u64) -> Limits {
        Limits {
            min_free_memory: 4 * GB,
            min_free_disk: build * GB,
            min_free_disk_light: light * GB,
        }
    }

    fn set(build: Option<f64>, light: Option<f64>) -> Set {
        Set {
            min_free_disk_gb: build,
            min_free_disk_light_gb: light,
        }
    }

    /// Unset, the serve options apply; a floor set at run time replaces its
    /// option, 0 turns the hold off, the light floor follows the build floor
    /// while neither names one of its own, and it is never above the build
    /// floor. The memory floor is left alone.
    #[test]
    fn the_floors_in_force_follow_the_settings_and_light_stays_at_most_the_build_floor() {
        let floors = |s: Set, o: Limits| {
            let l = s.in_force(o);
            assert_eq!(l.min_free_memory, 4 * GB, "memory is not a disk floor");
            (l.min_free_disk / GB, l.min_free_disk_light / GB)
        };
        assert_eq!(floors(set(None, None), option(25, 10)), (25, 10));
        assert_eq!(floors(set(Some(40.0), None), option(25, 10)), (40, 10));
        assert_eq!(
            floors(set(Some(40.0), None), option(25, 25)),
            (40, 40),
            "no light floor anywhere: it follows the build floor"
        );
        assert_eq!(
            floors(set(Some(5.0), None), option(25, 10)),
            (5, 5),
            "at most the build floor"
        );
        assert_eq!(floors(set(None, Some(3.0)), option(25, 10)), (25, 3));
        assert_eq!(floors(set(None, Some(0.0)), option(25, 10)), (25, 0));
        assert_eq!(
            floors(set(Some(10.0), Some(30.0)), option(25, 10)),
            (10, 10)
        );
        assert_eq!(floors(set(Some(0.0), None), option(25, 10)), (0, 0), "off");
        assert_eq!(floors(set(Some(2.5), None), option(0, 0)).0, 2);
    }

    #[test]
    fn the_argument_is_gb_or_default() {
        assert_eq!("40".parse(), Ok(Setting::At(40.0)));
        assert_eq!("2.5".parse(), Ok(Setting::At(2.5)));
        assert_eq!("0".parse(), Ok(Setting::At(0.0)));
        assert_eq!("default".parse(), Ok(Setting::Default));
        for bad in ["-1", "100001", "inf", "NaN", "lots", ""] {
            assert!(bad.parse::<Setting>().is_err(), "{bad}");
        }
    }

    /// A field left out keeps its floor, `null` forgets it, an empty body
    /// and an out-of-range value are refused by name.
    #[test]
    fn the_request_names_a_floor_and_refuses_out_of_range_ones() {
        let req = |s: &str| serde_json::from_str::<Request>(s).map(Request::checked);
        let ok = |s: &str| req(s).unwrap().unwrap();
        assert_eq!(
            ok(r#"{"min_free_disk_gb":10}"#),
            Request {
                min_free_disk_gb: Some(Some(10.0)),
                min_free_disk_light_gb: None,
            }
        );
        assert_eq!(
            ok(r#"{"min_free_disk_gb":null,"min_free_disk_light_gb":2}"#),
            Request {
                min_free_disk_gb: Some(None),
                min_free_disk_light_gb: Some(Some(2.0)),
            }
        );
        let refused = |s: &str| req(s).unwrap().unwrap_err();
        assert!(
            refused("{}").contains("min_free_disk_gb"),
            "names the fields"
        );
        let why = refused(r#"{"min_free_disk_gb":-1}"#);
        assert!(why.starts_with("slot: the disk floor"), "{why}");
        let why = refused(r#"{"min_free_disk_light_gb":100001}"#);
        assert!(why.starts_with("slot: the light disk floor"), "{why}");
        assert!(req(r#"{"min_free_disk_gb":"9"}"#).is_err());

        assert_eq!(Request::of(None, None), None, "no arguments: only read");
        assert_eq!(
            Request::of(Some(Setting::Default), None),
            Some(Request {
                min_free_disk_gb: Some(None),
                min_free_disk_light_gb: Some(None),
            }),
            "`default` forgets both"
        );
        assert_eq!(
            Request::of(Some(Setting::Default), Some(Setting::At(3.0))),
            Some(Request {
                min_free_disk_gb: Some(None),
                min_free_disk_light_gb: Some(Some(3.0)),
            })
        );
        assert_eq!(
            Request::of(None, Some(Setting::At(3.0))),
            Some(Request {
                min_free_disk_gb: None,
                min_free_disk_light_gb: Some(Some(3.0)),
            })
        );
        assert_eq!(
            serde_json::to_string(&Request::of(Some(Setting::At(10.0)), None).unwrap()).unwrap(),
            r#"{"min_free_disk_gb":10.0}"#
        );
        let applied = set(Some(40.0), Some(5.0)).apply(ok(r#"{"min_free_disk_gb":null}"#));
        assert_eq!(applied, set(None, Some(5.0)), "the light floor is kept");
    }

    #[test]
    fn the_view_says_what_is_in_force_and_where_it_comes_from() {
        assert_eq!(
            View::of(set(None, None), option(25, 25)).render(),
            "builds wait below 25.0 GB free (`--min-free-disk`)\n\
             a job with no compile in its last 5 runs waits below 25.0 GB free \
             (the build floor)\n"
        );
        let v = View::of(set(Some(40.0), Some(5.0)), option(25, 10));
        assert_eq!((v.floor, v.light_floor), (40 * GB, 5 * GB));
        assert_eq!(
            v.render(),
            "builds wait below 40.0 GB free (set with `slot min-free-disk`; \
             `--min-free-disk` is 25.0 GB)\n\
             a job with no compile in its last 5 runs waits below 5.0 GB free \
             (set with `slot min-free-disk --light`; `--min-free-disk-light` is 10.0 GB)\n"
        );
        assert_eq!(
            View::of(set(Some(5.0), None), option(25, 10)).render(),
            "builds wait below 5.0 GB free (set with `slot min-free-disk`; \
             `--min-free-disk` is 25.0 GB)\n\
             a job with no compile in its last 5 runs waits below 5.0 GB free \
             (`--min-free-disk-light`; at most the build floor)\n"
        );
        assert_eq!(
            View::of(set(Some(0.0), None), option(25, 10)).render(),
            "the disk hold is off: jobs start on any free space (set with \
             `slot min-free-disk`; `--min-free-disk` is 25.0 GB)\n"
        );
    }
}
