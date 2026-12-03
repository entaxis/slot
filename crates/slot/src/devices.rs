//! Devices a job needs and a host has, such as the GPU a Vulkan test runs
//! on.
//!
//! A host's devices are names with a count of units (`gpu=1`): `slot serve
//! --devices`, else what [`detect`] reads. A job names the devices it needs
//! (`slot --needs gpu`, `SLOT_NEEDS`, `.slot.toml` `[needs]`). While it runs
//! on a host it holds one unit of each, so with `gpu=1` two GPU jobs run one
//! after the other; `gpu=2` lets two share it. A node advertises its devices
//! in its row ([`crate::types::Node::devices`]), and the daemon hands a job
//! only to a node that has every device the job needs.

use std::collections::BTreeMap;
use std::path::Path;

/// Device names and their units.
pub type Devices = BTreeMap<String, u32>;

/// The device [`detect`] finds.
pub const GPU: &str = "gpu";

/// Whether `name` may name a device: lower-case letters, digits, `-` and `_`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// A host's devices from `gpu`, `gpu=2` or `gpu,fpga=1`; a name without a
/// count has one unit. An empty text or `none` is no device.
pub fn parse(spec: &str) -> Result<Devices, String> {
    let mut out = Devices::new();
    let spec = spec.trim();
    if spec.is_empty() || spec == "none" {
        return Ok(out);
    }
    for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (name, units) = match part.split_once('=') {
            Some((n, u)) => {
                let units: u32 = u
                    .trim()
                    .parse()
                    .map_err(|_| format!("device {part}: the units are not a number"))?;
                (n.trim(), units)
            }
            None => (part, 1),
        };
        if !valid_name(name) {
            return Err(format!(
                "device `{name}`: use lower-case letters, digits, `-` and `_`"
            ));
        }
        if units > 0 {
            out.insert(name.to_string(), units);
        }
    }
    Ok(out)
}

/// The devices a job needs, from the names given (`gpu`, or `gpu,fpga` in
/// one word): sorted, each once.
pub fn parse_needs<S: AsRef<str>>(names: &[S]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for word in names {
        for name in word.as_ref().split(',').map(str::trim) {
            if name.is_empty() {
                continue;
            }
            if !valid_name(name) {
                return Err(format!(
                    "--needs `{name}`: a device is named with lower-case letters, digits, `-` and `_`"
                ));
            }
            out.push(name.to_string());
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// The devices of the machine: one `gpu` unit per render node in `dri`
/// (`/dev/dri/renderD*`), none without one.
pub fn detect_in(dri: &Path) -> Devices {
    let gpus = std::fs::read_dir(dri).map_or(0, |d| {
        d.filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("renderD"))
            .count()
    });
    let mut out = Devices::new();
    if gpus > 0 {
        out.insert(GPU.into(), u32::try_from(gpus).unwrap_or(u32::MAX));
    }
    out
}

/// [`detect_in`] of `/dev/dri`.
pub fn detect() -> Devices {
    detect_in(Path::new("/dev/dri"))
}

/// The devices of `needs` that `have` lacks.
pub fn missing<'a>(needs: &'a [String], have: &Devices) -> Vec<&'a str> {
    needs
        .iter()
        .filter(|d| have.get(d.as_str()).copied().unwrap_or(0) == 0)
        .map(String::as_str)
        .collect()
}

/// Whether `have` has every device of `needs`.
pub fn covers(have: &Devices, needs: &[String]) -> bool {
    missing(needs, have).is_empty()
}

/// The `local_reason` of a job that stays on this host for its devices:
/// `needs gpu`.
pub fn reason(needs: &[String]) -> String {
    format!("needs {}", needs.join(", "))
}

/// `gpu=1, fpga=2`, or `none`.
pub fn render(have: &Devices) -> String {
    if have.is_empty() {
        return "none".into();
    }
    have.iter()
        .map(|(n, u)| format!("{n}={u}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Why a job that needs `needs` may not start on a host with `have` while
/// the jobs `holders` (id and needs) hold units there and the jobs `ahead`,
/// served before it, wait for them: `device gpu: not on this host`,
/// `device gpu: in use by job 12` for the first device whose units are all
/// held, or `device gpu: goes to job 13 first` when the units left go to
/// the jobs ahead. `None` when a unit of every device it needs is free and
/// no job ahead takes it.
pub fn wait(
    needs: &[String],
    have: &Devices,
    holders: &[(i64, &[String])],
    ahead: &[(i64, &[String])],
) -> Option<String> {
    let of = |jobs: &[(i64, &[String])], d: &String| -> Vec<i64> {
        jobs.iter()
            .filter(|(_, n)| n.contains(d))
            .map(|(id, _)| *id)
            .collect()
    };
    let named = |ids: &[i64]| {
        let list = ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let jobs = if ids.len() == 1 { "job" } else { "jobs" };
        format!("{jobs} {list}")
    };
    for d in needs {
        let units = have.get(d).copied().unwrap_or(0) as usize;
        if units == 0 {
            return Some(format!("device {d}: not on this host"));
        }
        let by = of(holders, d);
        if by.len() >= units {
            return Some(format!("device {d}: in use by {}", named(&by)));
        }
        let first = of(ahead, d);
        if by.len() + first.len() >= units {
            return Some(format!("device {d}: goes to {} first", named(&first)));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn a_host_names_its_devices_with_units() {
        assert_eq!(parse("").unwrap(), Devices::new());
        assert_eq!(parse("none").unwrap(), Devices::new());
        assert_eq!(render(&parse("gpu").unwrap()), "gpu=1");
        assert_eq!(render(&parse(" gpu=2 , fpga ").unwrap()), "fpga=1, gpu=2");
        assert_eq!(render(&parse("gpu=0").unwrap()), "none");
        assert!(parse("gpu=x").is_err());
        assert!(parse("GPU").is_err());
    }

    #[test]
    fn a_job_names_what_it_needs_once_each() {
        assert_eq!(
            parse_needs(&["gpu", "fpga,gpu", ""]).unwrap(),
            names(&["fpga", "gpu"])
        );
        assert!(parse_needs(&["gpu x"]).is_err());
    }

    #[test]
    fn a_render_node_is_a_gpu_and_none_is_no_device() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(detect_in(&d.path().join("absent")), Devices::new());
        std::fs::write(d.path().join("card0"), "").unwrap();
        assert_eq!(detect_in(d.path()), Devices::new());
        std::fs::write(d.path().join("renderD128"), "").unwrap();
        assert_eq!(render(&detect_in(d.path())), "gpu=1");
    }

    #[test]
    fn a_job_waits_while_every_unit_it_needs_is_held() {
        let gpu = names(&["gpu"]);
        let one = parse("gpu").unwrap();
        assert_eq!(wait(&gpu, &one, &[], &[]), None);
        assert_eq!(
            wait(&gpu, &one, &[(12, &gpu)], &[]),
            Some("device gpu: in use by job 12".into())
        );
        let two = parse("gpu=2").unwrap();
        assert_eq!(wait(&gpu, &two, &[(12, &gpu)], &[]), None);
        assert_eq!(
            wait(&gpu, &two, &[(12, &gpu), (13, &gpu)], &[]),
            Some("device gpu: in use by jobs 12, 13".into())
        );
        assert_eq!(
            wait(&gpu, &Devices::new(), &[], &[]),
            Some("device gpu: not on this host".into())
        );
        assert_eq!(wait(&[], &Devices::new(), &[], &[]), None);
        assert_eq!(missing(&gpu, &two), Vec::<&str>::new());
        assert!(!covers(&Devices::new(), &gpu));
        assert_eq!(reason(&gpu), "needs gpu");
    }

    #[test]
    fn a_free_unit_goes_to_the_jobs_ahead_first() {
        let (gpu, fpga) = (names(&["gpu"]), names(&["fpga"]));
        let one = parse("gpu").unwrap();
        assert_eq!(
            wait(&gpu, &one, &[], &[(13, &gpu)]),
            Some("device gpu: goes to job 13 first".into())
        );
        assert_eq!(
            wait(&gpu, &one, &[(12, &gpu)], &[(13, &gpu)]),
            Some("device gpu: in use by job 12".into()),
            "a unit in use is named before the line"
        );
        assert_eq!(wait(&gpu, &one, &[], &[(13, &fpga)]), None);
        let two = parse("gpu=2").unwrap();
        assert_eq!(wait(&gpu, &two, &[], &[(13, &gpu)]), None);
        assert_eq!(
            wait(&gpu, &two, &[(12, &gpu)], &[(13, &gpu)]),
            Some("device gpu: goes to job 13 first".into())
        );
        assert_eq!(
            wait(&gpu, &two, &[], &[(13, &gpu), (14, &gpu)]),
            Some("device gpu: goes to jobs 13, 14 first".into())
        );
    }
}
