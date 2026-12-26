//! 托盘定时做的杂事（定时备份、自动检查更新）上次做到哪了，存 `chores.json`。只管到没到点和落盘，做在引擎。
use crate::store::write_private;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Chores {
    /// 上次定时备份，Unix 秒。和上一份相同、没存的也算
    pub backup_at: u64,
    /// 上次存的那一份：文件名和内容摘要（`Backup::fingerprint`）
    pub backup_file: String,
    pub backup_print: String,
    /// 等着传到 WebDAV 上的那一份
    pub upload: Option<String>,
    /// 上次自动检查更新，Unix 秒。没查成的不算
    pub checked_at: u64,
    /// 查到的最新版本，按 `CantaBox`、内核名。和现在的比过才知道要不要提示
    pub found: BTreeMap<String, String>,
}

const FILE: &str = "chores.json";

impl Chores {
    /// 没有、读不出来都从头来：最多多做一次
    pub fn load(dir: &Path) -> Chores {
        let bytes = std::fs::read(dir.join(FILE)).unwrap_or_default();
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        write_private(&dir.join(FILE), &serde_json::to_vec_pretty(self)?)
    }
}

/// 到点了吗。按墙上时间算，睡过去、重启之后都补得上；`every` 为 0 = 关着。
/// 上次在将来说明系统时间往回调过，不能一直等到那时候
pub fn due(last: u64, every: u64, now: u64) -> bool {
    every > 0 && (last > now || now - last >= every)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_cases() {
        let now = 1_000_000;
        for (last, every, want) in [
            (0, 0, false),
            (now - 10, 0, false),
            (0, 3600, true),
            (now, 3600, false),
            (now - 3599, 3600, false),
            (now - 3600, 3600, true),
            (now - 9 * 3600, 3600, true),
            (now + 1, 3600, true),
        ] {
            assert_eq!(due(last, every, now), want, "{last} {every}");
        }
    }

    #[test]
    fn chores_are_kept_privately() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(Chores::load(d.path()), Chores::default());
        let c = Chores {
            backup_at: 5,
            backup_file: "x".into(),
            ..Default::default()
        };
        c.save(d.path()).unwrap();
        assert_eq!(Chores::load(d.path()), c);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = d.path().join(FILE).metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
        for junk in ["", "{", "[]", r#"{"backup_at": "x"}"#] {
            std::fs::write(d.path().join(FILE), junk).unwrap();
            assert_eq!(Chores::load(d.path()), Chores::default(), "{junk}");
        }
    }
}
