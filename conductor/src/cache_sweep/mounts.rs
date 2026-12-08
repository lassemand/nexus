//! Which [`TimeRule`] a path allows, from its mount options.
//!
//! Conductor's volume is btrfs mounted `noatime` (checked on the cluster,
//! NEX-324), so access times never change there and the fingerprint rule is
//! the one in use; the check stays automatic so a remount changes it without a
//! code change.

use std::path::{Component, Path, PathBuf};

use super::TimeRule;

/// The rule for `path`: [`TimeRule::Fingerprint`] when the mount holding it is
/// `noatime` or its mount options cannot be read, else [`TimeRule::Atime`].
pub fn time_rule_for(path: &Path) -> TimeRule {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    match std::fs::read_to_string("/proc/self/mountinfo") {
        Ok(info) => rule_from_mountinfo(&info, &canonical),
        Err(error) => {
            tracing::warn!(%error, "cannot read mountinfo; using the fingerprint rule");
            TimeRule::Fingerprint
        }
    }
}

/// Picks the mount whose mount point is the longest prefix of `path` and
/// reads its per-mount options (the sixth field of `/proc/self/mountinfo`).
pub fn rule_from_mountinfo(mountinfo: &str, path: &Path) -> TimeRule {
    let mut best: Option<(usize, bool)> = None;
    for line in mountinfo.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        if fields.len() < 6 {
            continue;
        }
        let mount_point = unescape(fields[4]);
        if !path.starts_with(&mount_point) {
            continue;
        }
        let depth = mount_point
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count();
        let noatime = fields[5].split(',').any(|o| o == "noatime");
        if best.is_none_or(|(d, _)| depth >= d) {
            best = Some((depth, noatime));
        }
    }
    match best {
        Some((_, false)) => TimeRule::Atime,
        _ => TimeRule::Fingerprint,
    }
}

fn unescape(field: &str) -> PathBuf {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 4 <= bytes.len() {
            let code = std::str::from_utf8(&bytes[i + 1..i + 4])
                .ok()
                .and_then(|s| u8::from_str_radix(s, 8).ok());
            if let Some(code) = code {
                out.push(code);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    PathBuf::from(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &str = "\
24 1 0:22 / / rw,relatime - overlay overlay rw
5386 5373 0:38 /k8s/pvc /data rw,noatime - btrfs /dev/vdb1 rw,ssd
5390 5386 0:38 /k8s/pvc/target /data/target rw,relatime - btrfs /dev/vdb1 rw,ssd
5391 24 0:40 / /mnt/with\\040space rw,noatime - tmpfs tmpfs rw";

    #[test]
    fn noatime_mount_uses_fingerprints() {
        assert_eq!(
            rule_from_mountinfo(INFO, Path::new("/data/worktrees/x")),
            TimeRule::Fingerprint
        );
    }

    #[test]
    fn the_longest_mount_point_wins() {
        assert_eq!(
            rule_from_mountinfo(INFO, Path::new("/data/target/debug")),
            TimeRule::Atime
        );
        assert_eq!(
            rule_from_mountinfo(INFO, Path::new("/home/agent")),
            TimeRule::Atime
        );
    }

    #[test]
    fn escaped_mount_points_are_matched() {
        assert_eq!(
            rule_from_mountinfo(INFO, Path::new("/mnt/with space/t")),
            TimeRule::Fingerprint
        );
    }

    #[test]
    fn a_prefix_must_end_at_a_component() {
        assert_eq!(
            rule_from_mountinfo(INFO, Path::new("/database")),
            TimeRule::Atime
        );
    }
}
