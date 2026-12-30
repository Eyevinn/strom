//! How long the same picture has been going out, for the log (#1865).

/// A standstill this long is one a viewer sees.
pub(super) const SEEN_NS: i64 = 200_000_000;

/// The end of a standstill.
#[derive(Debug, PartialEq)]
pub(super) struct Stood {
    /// Running time from the picture's first tick to the next picture's.
    pub ns: i64,
    /// Ticks in it on which no frame was decoded for the time.
    pub misses: u64,
}

#[derive(Default)]
pub(super) struct Stall {
    shown: Option<i64>,
    since: i64,
    misses: u64,
}

impl Stall {
    /// Take the tick at `rt`, which shows the frame of TAI `shown` at `speed`,
    /// with `misses` counted so far. Below 1x a picture stays by design.
    pub(super) fn tick(
        &mut self,
        rt: i64,
        shown: Option<i64>,
        speed: f64,
        misses: u64,
    ) -> Option<Stood> {
        let playing = speed >= 1.0;
        if playing && shown == self.shown {
            return None;
        }
        let ns = rt - self.since;
        let stood = (playing && self.shown.is_some() && ns >= SEEN_NS).then(|| Stood {
            ns,
            misses: misses.saturating_sub(self.misses),
        });
        *self = Self {
            shown,
            since: rt,
            misses,
        };
        stood
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    #[test]
    fn a_standstill_is_told_once_when_it_ends() {
        let mut s = Stall::default();
        assert_eq!(s.tick(0, Some(1), 1.0, 0), None);
        for k in 1..10 {
            assert_eq!(s.tick(k * 40 * MS, Some(1), 1.0, k as u64), None);
        }
        let stood = Stood {
            ns: 400 * MS,
            misses: 10,
        };
        assert_eq!(s.tick(400 * MS, Some(2), 1.0, 10), Some(stood));
        assert_eq!(s.tick(440 * MS, Some(3), 1.0, 10), None);
    }

    #[test]
    fn a_pause_is_not_a_standstill() {
        let mut s = Stall::default();
        s.tick(0, Some(1), 1.0, 0);
        for k in 1..20 {
            assert_eq!(s.tick(k * 40 * MS, Some(1), 0.0, 0), None);
        }
        assert_eq!(s.tick(800 * MS, Some(2), 1.0, 0), None);
    }
}
