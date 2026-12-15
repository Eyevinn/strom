//! The live edge between its steps.

/// Steps of the live edge kept for the estimate.
const EDGE_STEPS: usize = 16;
/// Edge steps closer together than this (host time) count as one.
const EDGE_COALESCE_NS: i64 = 250_000_000;

/// The live edge between its steps. The index grows one segment at a time,
/// so the known edge jumps (once a second for 1 s segments) while capture
/// goes on all the time. Each step tells when (host monotonic time) media up
/// to which instant was known; the media grows at 1x, so the edge now is at
/// least `m_now + max(e_k - m_k)` over recent steps (the step seen with the
/// least delay sets the line). Kept within one step of the known edge, and
/// only while the edge grows. The estimate never steps back, not even when
/// the edge itself goes back (another source, an angle with less media): it
/// holds until the edge passes it again. A new run starts a new tracker.
#[derive(Debug, Default)]
pub struct EdgeTracker {
    steps: std::collections::VecDeque<(i64, i64)>,
    /// The last estimate given: the floor of the next one.
    last: Option<i64>,
}

impl EdgeTracker {
    /// The known edge `edge` at host time `mono` (ns, monotonic). Whether
    /// the edge is new (a step, or a step back).
    pub fn observe(&mut self, mono: i64, edge: i64) -> bool {
        match self.steps.back() {
            Some(&(_, last)) if edge == last => return false,
            // Went back: another source or angle. The steps start over (the
            // estimate is not growing until the edge has stepped again); the
            // estimate keeps its floor.
            Some(&(_, last)) if edge < last => {
                self.steps.clear();
            }
            _ => {}
        }
        // Angles step one after the other: the common edge moves a few ms
        // when the first does, the rest when the last does. Steps that close
        // in time are one step, seen when it completed.
        if let Some(last) = self.steps.back_mut() {
            if mono - last.0 < EDGE_COALESCE_NS {
                *last = (mono, edge);
                return true;
            }
        }
        self.steps.push_back((mono, edge));
        while self.steps.len() > EDGE_STEPS {
            self.steps.pop_front();
        }
        true
    }

    /// Host time (monotonic ns) the edge last stepped.
    pub fn last_seen(&self) -> Option<i64> {
        self.steps.back().map(|&(m, _)| m)
    }

    /// Median step of the edge, once it has stepped twice.
    pub fn step(&self) -> Option<i64> {
        let mut d: Vec<i64> = self
            .steps
            .iter()
            .zip(self.steps.iter().skip(1))
            .map(|(a, b)| b.1 - a.1)
            .collect();
        if d.len() < 2 {
            return None;
        }
        d.sort_unstable();
        Some(d[d.len() / 2])
    }

    /// The estimated edge at `mono`, and whether the edge is growing. Not
    /// growing (fewer than three steps, or none for three step lengths): the
    /// known edge, or the last estimate if that was later.
    pub fn estimate(&mut self, mono: i64, edge: i64) -> (i64, bool) {
        let (raw, growing) = self.raw_estimate(mono, edge);
        let est = self.last.map_or(raw, |l| l.max(raw));
        self.last = Some(est);
        (est, growing)
    }

    fn raw_estimate(&self, mono: i64, edge: i64) -> (i64, bool) {
        let (Some(step), Some(&(last_m, _))) = (self.step(), self.steps.back()) else {
            return (edge, false);
        };
        if mono - last_m > 3 * step {
            return (edge, false);
        }
        let offset = self.steps.iter().map(|&(m, e)| e - m).max().unwrap_or(0);
        ((mono + offset).clamp(edge, edge + step), true)
    }
}

/// How long a lag sample counts.
const LAG_WINDOW_NS: i64 = 120_000_000_000;

/// The least lag of the known live edge behind the wall clock seen lately,
/// shared by every group that reads the same store.
///
/// The index learns of a segment some time after it was recorded, and each
/// group sees that at its own phase of its own polls (one poll a segment).
/// A group that took the edge it knows as "now" would sit up to one
/// segment away from another group of the same store, and stay there. The
/// least lag over all of them is a property of the store and the recorder,
/// not of a poll: every group takes the same value, so the live edge they
/// derive from the wall clock (`wall - lag`) is the same instant for all.
/// A sliding-window minimum: new samples that are lower take effect at
/// once, old ones age out after [`LAG_WINDOW_NS`].
#[derive(Debug, Default)]
struct LagWindow {
    /// (host monotonic ns, lag ns), lags rising from the front.
    samples: std::collections::VecDeque<(i64, i64)>,
    /// What the groups use: the least lag, moved towards it at most
    /// [`LAG_SLEW_NS_PER_S`] (host time of the last move, the lag).
    value: Option<(i64, i64)>,
}

/// The fastest the shared lag may move, ns per second. The live cursor
/// follows the lag, so a new low sample from another flow (or an old one
/// aging out) must be a drift, not a step.
const LAG_SLEW_NS_PER_S: i64 = 5_000_000;

/// A lag this much below the shared value is not a drift but a different
/// situation (the first samples of a store were from an old flow): the value
/// takes it at once. The line moves forward, the groups' cursors are then
/// behind it, and the lost-edge path takes them to live, where they belong; a
/// slew of 5 ms a second would take hours. Only downwards: a rise moves the
/// line back, the cursors would be ahead of it and close that at the cursor's
/// own slew (minutes), so a rise stays a drift.
const LAG_SNAP_NS: i64 = 5_000_000_000;

/// The greatest lag that counts as a live edge. A group reading an old or
/// ended flow sees an edge hours behind the wall clock; that is not the lag of
/// the store and must not become the shared one. With no other live group in
/// the store there is then no shared lag, and a group plays from the edge its
/// index knows; with one, it takes that group's lag.
const MAX_LIVE_LAG_NS: i64 = 30_000_000_000;

impl LagWindow {
    fn add(&mut self, mono: i64, lag: i64) {
        while self.samples.back().is_some_and(|&(_, l)| l >= lag) {
            self.samples.pop_back();
        }
        self.samples.push_back((mono, lag));
        self.expire(mono);
    }

    fn expire(&mut self, mono: i64) {
        while self
            .samples
            .front()
            .is_some_and(|&(m, _)| mono - m > LAG_WINDOW_NS)
        {
            self.samples.pop_front();
        }
    }

    fn least(&mut self, mono: i64) -> Option<i64> {
        self.expire(mono);
        let Some(target) = self.samples.front().map(|&(_, l)| l) else {
            // Nothing seen lately: what was known is out of date, and a later
            // sample must not slew from it.
            self.value = None;
            return None;
        };
        let v = match self.value {
            None => target,
            Some((_, v)) if v - target > LAG_SNAP_NS => target,
            Some((m, v)) => {
                let max =
                    (LAG_SLEW_NS_PER_S as i128 * (mono - m).max(0) as i128 / 1_000_000_000) as i64;
                v + (target - v).clamp(-max, max)
            }
        };
        self.value = Some((mono, v));
        Some(v)
    }
}

type LagMap = std::sync::Mutex<std::collections::HashMap<String, LagWindow>>;

/// Per store (empty for none): the registry is shared by every flow.
static LAGS: std::sync::LazyLock<LagMap> = std::sync::LazyLock::new(Default::default);

fn lags() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, LagWindow>> {
    LAGS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A new live edge was seen: the wall clock (TAI ns) read when it was, less
/// the edge. Sent by [`super::ReplayTimeline::bounds`].
///
/// A lag over [`MAX_LIVE_LAG_NS`] is not taken: it is a group on an old flow.
pub fn observe_lag(store: &str, mono: i64, lag: i64) {
    if lag > MAX_LIVE_LAG_NS {
        return;
    }
    lags().entry(store.to_string()).or_default().add(mono, lag);
}

/// The least lag seen lately in `store`.
pub fn shared_lag(store: &str, mono: i64) -> Option<i64> {
    lags().get_mut(store)?.least(mono)
}

#[cfg(test)]
mod lag_tests {
    use super::*;

    const S: i64 = 1_000_000_000;

    /// The first sample of a store came from a group on an old flow (hours
    /// behind). A live group's small lag must replace it at once, not after the
    /// 5 ms a second the slew allows.
    #[test]
    fn a_far_lower_lag_replaces_a_stale_value_at_once() {
        let mut w = LagWindow::default();
        w.add(0, 3600 * S);
        assert_eq!(w.least(0), Some(3600 * S));
        w.add(S, S / 2);
        assert_eq!(w.least(S), Some(S / 2));
    }

    /// A store quiet for longer than the window: the value is dropped, and the
    /// next sample is taken as it is, not slewed from the old figure.
    #[test]
    fn a_quiet_store_forgets_its_value() {
        let mut w = LagWindow::default();
        w.add(0, 2 * S);
        assert_eq!(w.least(0), Some(2 * S));
        assert_eq!(w.least(130 * S), None);
        w.add(130 * S, S);
        assert_eq!(w.least(130 * S), Some(S));
    }

    /// A rise (the lowest sample ages out, the rest are higher) is a drift too,
    /// however large: it moves the line back, and the cursor would be ahead of it.
    #[test]
    fn a_rise_is_a_drift_not_a_step() {
        let mut w = LagWindow::default();
        w.add(0, S);
        assert_eq!(w.least(0), Some(S));
        w.add(100 * S, 10 * S);
        assert_eq!(w.least(100 * S), Some(S));
        // The low sample is out of the window: 30 s of the slew, 150 ms.
        assert_eq!(w.least(130 * S), Some(S + 30 * LAG_SLEW_NS_PER_S));
    }

    /// Small differences between groups still drift, never step.
    #[test]
    fn a_small_difference_still_slews() {
        let mut w = LagWindow::default();
        w.add(0, 2 * S);
        assert_eq!(w.least(0), Some(2 * S));
        w.add(S, S);
        // One second later: 5 ms of the 1 s.
        assert_eq!(w.least(S), Some(2 * S - LAG_SLEW_NS_PER_S));
    }

    /// A group on an old flow adds nothing to the shared lag.
    #[test]
    fn an_old_flow_does_not_set_the_lag() {
        observe_lag("edge-test-old-flow", 0, 3600 * S);
        assert_eq!(shared_lag("edge-test-old-flow", 0), None);
        observe_lag("edge-test-old-flow", S, 2 * S);
        assert_eq!(shared_lag("edge-test-old-flow", S), Some(2 * S));
    }
}
