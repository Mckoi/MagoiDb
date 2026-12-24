//! How long a partition keeps its old versions.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use super::{Reader, Time, WireError, Writer};

/// How long something is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    For(Duration),
    Forever,
}

/// The most snapshots that one partition keeps. The oldest go beyond that.
pub const MOST_SNAPSHOTS: u64 = 10_000;

/// Which versions from before the window are kept: the *snapshots*.
///
/// Time is divided at the multiples of `every`, counted from 1970 in UTC. With a day those are
/// the midnights. A snapshot is the version that was the newest at such a moment. If nothing
/// changed from one to the next, the two have one snapshot.
///
/// A snapshot is kept while it is needed for a moment within `keep`. The newest `at_least`
/// stay however old they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshots {
    pub every: Duration,
    pub keep: Keep,
    pub at_least: u64,
}

impl Snapshots {
    /// How many are kept at least when a command line does not say.
    const AT_LEAST: u64 = 10;

    /// Snapshots as a command line gives them, or `none` for no snapshots.
    pub fn or_none(text: &str) -> Result<Option<Self>, String> {
        match text {
            "none" => Ok(None),
            text => text.parse().map(Some),
        }
    }
}

/// A version from before the window that is kept as a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeptSnapshot {
    /// The index of the version in the partition's log.
    pub index: u64,
    /// When it was committed.
    pub time: Time,
    /// The root of its tree.
    pub root: Option<u128>,
}

/// Which versions of a partition are kept. The *window* is `versions`: every version that was
/// the newest at some moment within it is kept. A partition that changes rarely keeps more
/// than that, since it never has fewer than `at_least` versions to go back to. Of the versions
/// before those, `snapshots` says which are kept, or none are.
///
/// Only versions that changed something count for `at_least`. The newest version is always
/// kept, so 0 means the same as 1.
///
/// A longer window brings no version back. It holds for the versions there are, and those
/// still to come. With [`Keep::Forever`] nothing is dropped at all, and that holds for the
/// snapshots there are too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    pub versions: Keep,
    pub at_least: u64,
    pub snapshots: Option<Snapshots>,
}

impl Default for Retention {
    /// Every version is kept. If a window is set, 100 versions at least stay.
    fn default() -> Self {
        Self {
            versions: Keep::Forever,
            at_least: 100,
            snapshots: None,
        }
    }
}

impl fmt::Display for Keep {
    /// The window in the largest unit of which it has two or more, all whole.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Keep::For(window) = self else {
            return write!(f, "for ever");
        };
        let ms = window.as_millis();
        let units = [
            (86_400_000, "days"),
            (3_600_000, "hours"),
            (60_000, "minutes"),
            (1_000, "seconds"),
        ];
        match units
            .iter()
            .find(|(unit, _)| ms >= 2 * unit && ms % unit == 0)
        {
            Some((unit, name)) => write!(f, "{} {name}", ms / unit),
            None => write!(f, "{ms} ms"),
        }
    }
}

impl FromStr for Keep {
    type Err = String;

    /// A window as a command line gives it: `90d`, `36h`, `45m`, `30s` or `forever`.
    fn from_str(text: &str) -> Result<Self, String> {
        if text == "forever" {
            return Ok(Keep::Forever);
        }
        let units = [('d', 86_400), ('h', 3_600), ('m', 60), ('s', 1)];
        let window = units.iter().find_map(|(unit, seconds)| {
            let count: u64 = text.strip_suffix(*unit)?.parse().ok()?;
            Some(Duration::from_secs(count.checked_mul(*seconds)?))
        });
        window
            .map(Keep::For)
            .ok_or_else(|| format!("{text} is no window: give one such as 90d or 36h, or forever"))
    }
}

impl FromStr for Snapshots {
    type Err = String;

    /// Snapshots as a command line gives them: `1d:180d:10` for one a day, kept for 180 days,
    /// 10 at least. The last part may be left out.
    fn from_str(text: &str) -> Result<Self, String> {
        let wrong =
            || format!("{text} is no rule for snapshots: give one such as 1d:180d:10, or none");
        let parts: Vec<&str> = text.split(':').collect();
        let (every, keep, at_least) = match parts[..] {
            [every, keep] => (every, keep, Self::AT_LEAST),
            [every, keep, at_least] => (every, keep, at_least.parse().map_err(|_| wrong())?),
            _ => return Err(wrong()),
        };
        let (every, keep): (Keep, Keep) = (
            every.parse().map_err(|_| wrong())?,
            keep.parse().map_err(|_| wrong())?,
        );
        match every {
            Keep::For(every) => Ok(Self {
                every,
                keep,
                at_least,
            }),
            Keep::Forever => Err(wrong()),
        }
    }
}

impl fmt::Display for Snapshots {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (every, keep, at_least) = (Keep::For(self.every), self.keep, self.at_least);
        write!(f, "a snapshot every {every} ")?;
        match keep {
            Keep::Forever => write!(f, "for ever"),
            keep => write!(f, "for {keep}, {at_least} at least"),
        }
    }
}

impl fmt::Display for Retention {
    /// The rest of the setting has no effect while every version is kept. It is printed as well
    /// unless it is the default, because it counts as soon as a window is set.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::default() {
            return write!(f, "every version");
        }
        let at_least = self.at_least.max(1);
        let snapshots = self.snapshots.map(|rule| format!("; {rule}"));
        let snapshots = snapshots.unwrap_or_default();
        match self.versions {
            Keep::Forever => write!(
                f,
                "every version (once a time is set: {at_least} at least{snapshots})"
            ),
            window => write!(f, "versions for {window}, {at_least} at least{snapshots}"),
        }
    }
}

/// What is to be changed in a [`Retention`]. The rest stays as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RetentionChange {
    pub versions: Option<Keep>,
    pub at_least: Option<u64>,
    /// `Some(None)` drops the snapshots there are, and keeps no more.
    pub snapshots: Option<Option<Snapshots>>,
}

impl RetentionChange {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// `retention` with the change made.
    pub fn of(&self, retention: Retention) -> Retention {
        Retention {
            versions: self.versions.unwrap_or(retention.versions),
            at_least: self.at_least.unwrap_or(retention.at_least),
            snapshots: self.snapshots.unwrap_or(retention.snapshots),
        }
    }

    pub(crate) fn encode(&self, w: &mut Writer) {
        w.option_u64(self.versions.map(Keep::millis));
        w.option_u64(self.at_least);
        w.bool(self.snapshots.is_some());
        if let Some(snapshots) = self.snapshots {
            encode_snapshots(snapshots, w);
        }
    }

    pub(crate) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(Self {
            versions: r.option_u64()?.map(Keep::from_millis),
            at_least: r.option_u64()?,
            snapshots: match r.bool()? {
                true => Some(decode_snapshots(r)?),
                false => None,
            },
        })
    }
}

fn encode_snapshots(snapshots: Option<Snapshots>, w: &mut Writer) {
    w.bool(snapshots.is_some());
    if let Some(s) = snapshots {
        w.u64(Keep::For(s.every).millis());
        w.u64(s.keep.millis());
        w.u64(s.at_least);
    }
}

fn decode_snapshots(r: &mut Reader) -> Result<Option<Snapshots>, WireError> {
    if !r.bool()? {
        return Ok(None);
    }
    Ok(Some(Snapshots {
        every: Duration::from_millis(r.u64()?),
        keep: Keep::from_millis(r.u64()?),
        at_least: r.u64()?,
    }))
}

impl KeptSnapshot {
    pub(crate) fn encode_all(all: &[Self], w: &mut Writer) {
        w.u32(all.len() as u32);
        for snapshot in all {
            w.u64(snapshot.index);
            w.u64(snapshot.time.0);
            w.option_u128(snapshot.root);
        }
    }

    pub(crate) fn decode_all(r: &mut Reader) -> Result<Vec<Self>, WireError> {
        let read = |r: &mut Reader| {
            Ok(Self {
                index: r.u64()?,
                time: Time(r.u64()?),
                root: r.option_u128()?,
            })
        };
        (0..r.count(17)?).map(|_| read(r)).collect()
    }
}

/// Stands for [`Keep::Forever`] where a number of milliseconds is written.
const FOREVER: u64 = u64::MAX;

impl Keep {
    /// The time in milliseconds, or `u64::MAX` for ever.
    pub fn millis(self) -> u64 {
        match self {
            Keep::For(d) => {
                u64::try_from(d.as_millis()).map_or(FOREVER - 1, |n| n.min(FOREVER - 1))
            }
            Keep::Forever => FOREVER,
        }
    }

    /// The reverse of [`millis`](Self::millis).
    pub fn from_millis(ms: u64) -> Self {
        match ms {
            FOREVER => Keep::Forever,
            ms => Keep::For(Duration::from_millis(ms)),
        }
    }
}

impl Retention {
    pub(crate) fn encode(&self, w: &mut Writer) {
        w.u64(self.versions.millis());
        w.u64(self.at_least);
        encode_snapshots(self.snapshots, w);
    }

    pub(crate) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(Self {
            versions: Keep::from_millis(r.u64()?),
            at_least: r.u64()?,
            snapshots: decode_snapshots(r)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_is_read_and_printed() {
        for (text, seconds, printed) in [
            ("90d", 90 * 86_400, "90 days"),
            ("48h", 2 * 86_400, "2 days"),
            ("1d", 86_400, "24 hours"),
            ("90m", 5_400, "90 minutes"),
            ("60s", 60, "60 seconds"),
            ("0s", 0, "0 ms"),
        ] {
            let window: Keep = text.parse().unwrap();
            assert_eq!(window, Keep::For(Duration::from_secs(seconds)), "{text}");
            assert_eq!(window.to_string(), printed);
            assert_eq!(Keep::from_millis(window.millis()), window);
        }
        assert_eq!("forever".parse(), Ok(Keep::Forever));
        assert_eq!(Keep::from_millis(Keep::Forever.millis()), Keep::Forever);
        // The longest window there is does not turn into for ever.
        let longest = Keep::For(Duration::MAX);
        assert_ne!(Keep::from_millis(longest.millis()), Keep::Forever);
        for wrong in [
            "",
            "d",
            "90",
            "-1d",
            "1.5d",
            "1w",
            "99999999999999999d",
            "é",
        ] {
            assert!(wrong.parse::<Keep>().is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_retention_is_printed_whole() {
        let snapshots = Some("1d:180d:12".parse().unwrap());
        let rule = "a snapshot every 24 hours for 180 days, 12 at least";
        let all = Retention::default();
        let few = Retention { at_least: 0, ..all };
        let days = Keep::For(Duration::from_secs(90 * 86_400));
        for (retention, printed) in [
            (all, "every version".to_string()),
            (
                few,
                "every version (once a time is set: 1 at least)".to_string(),
            ),
            (
                Retention { snapshots, ..all },
                format!("every version (once a time is set: 100 at least; {rule})"),
            ),
            (
                Retention {
                    versions: days,
                    ..few
                },
                "versions for 90 days, 1 at least".to_string(),
            ),
            (
                Retention {
                    versions: days,
                    snapshots,
                    ..all
                },
                format!("versions for 90 days, 100 at least; {rule}"),
            ),
        ] {
            assert_eq!(retention.to_string(), printed);
        }
    }

    #[test]
    fn snapshots_are_read_and_printed() {
        for (text, printed) in [
            (
                "1d:180d:12",
                "a snapshot every 24 hours for 180 days, 12 at least",
            ),
            (
                "6h:30d",
                "a snapshot every 6 hours for 30 days, 10 at least",
            ),
            ("7d:forever", "a snapshot every 7 days for ever"),
        ] {
            let snapshots: Snapshots = text.parse().unwrap();
            assert_eq!(snapshots.to_string(), printed);
        }
        assert_eq!(Snapshots::or_none("none"), Ok(None));
        let one = "1d:180d:12".parse().map(Some);
        assert_eq!(Snapshots::or_none("1d:180d:12"), one);
        for wrong in ["", "1d", "1d:", ":2d", "forever:1d", "1d:2d:x", "1d:2d:3:4"] {
            assert!(wrong.parse::<Snapshots>().is_err(), "{wrong}");
        }
    }
}
