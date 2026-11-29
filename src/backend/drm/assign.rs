//! Which CRTC drives which connector.
//!
//! Every connector limen wants to drive needs a CRTC its encoders can use
//! (`possible_crtcs`); a CRTC drives one connector (limen does not mirror).
//! The assignment is pure, so that the hard cases (more monitors than
//! CRTCs, CRTCs that only some connectors can use) are tested without
//! hardware. The rule:
//!
//! 1. A connector limen already drives keeps its CRTC. A driven output is
//!    never moved to another CRTC to make room for a new monitor: that
//!    would black out a working screen for a modeset.
//! 2. Which of the other connectors get a CRTC: in priority order (the
//!    device's connector order), each takes a free CRTC it can use; when
//!    none is free, a connector placed earlier in this round (never a
//!    driven one) moves to another CRTC it can use if that frees one (an
//!    augmenting path). So as many monitors as possible are driven, and a
//!    connector earlier in the order is never left out for a later one.
//! 3. Where those go: each on the CRTC driving it now (the previous
//!    master's or the firmware's routing, which then does not change) if
//!    that is free, the rest on the first free CRTC they can use (moving
//!    others of this round where needed, as above).
//! 4. Connectors left without a CRTC are not driven; they get one when a
//!    CRTC frees up (a monitor unplugged or an output disabled) and the
//!    assignment runs again.

use super::atomic::ObjectId;

/// A connector that wants a CRTC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrtcCandidate {
    pub connector: ObjectId,
    /// The CRTCs its encoders can use, in the device's order.
    pub possible: Vec<ObjectId>,
    /// The CRTC limen drives it with now: kept.
    pub driven: Option<ObjectId>,
    /// The CRTC driving it in the KMS state now (another master's, the
    /// firmware's): preferred if free.
    pub current: Option<ObjectId>,
}

/// The result: a CRTC for some connectors, none for the rest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Assignment {
    /// (connector, CRTC), in the order of the candidates.
    pub assigned: Vec<(ObjectId, ObjectId)>,
    /// Connectors without a CRTC, in the order of the candidates.
    pub left_out: Vec<ObjectId>,
}

impl Assignment {
    pub fn crtc(&self, connector: ObjectId) -> Option<ObjectId> {
        self.assigned
            .iter()
            .find(|(c, _)| *c == connector)
            .map(|(_, crtc)| *crtc)
    }
}

/// Assigns CRTCs to `candidates` (in priority order); see the module
/// documentation for the rule.
///
/// Two passes: the first finds which connectors can be driven (in
/// priority order, as many as possible); the second places exactly those,
/// each on its current CRTC where that is free, the rest wherever the
/// augmenting paths put them (a set that can be placed at all is placed
/// whole by them, whatever the starting point).
pub fn assign_crtcs(candidates: &[CrtcCandidate]) -> Assignment {
    // crtc -> index of the candidate that has it.
    let mut fixed_owner: Vec<(ObjectId, usize)> = Vec::new();
    let mut fixed = vec![false; candidates.len()];
    for (i, c) in candidates.iter().enumerate() {
        if let Some(crtc) = c.driven
            && c.possible.contains(&crtc)
            && !fixed_owner.iter().any(|(o, _)| *o == crtc)
        {
            fixed_owner.push((crtc, i));
            fixed[i] = true;
        }
    }
    let free: Vec<usize> = (0..candidates.len()).filter(|&i| !fixed[i]).collect();

    // Which connectors get a CRTC.
    let mut owner = fixed_owner.clone();
    for &i in &free {
        augment(candidates, &fixed, &mut owner, &mut Vec::new(), i);
    }
    let placed: Vec<usize> = free
        .iter()
        .copied()
        .filter(|&i| owner.iter().any(|(_, o)| *o == i))
        .collect();

    // Where: current routing first.
    let mut owner = fixed_owner;
    for &i in &placed {
        if let Some(crtc) = candidates[i].current
            && candidates[i].possible.contains(&crtc)
            && !owner.iter().any(|(o, _)| *o == crtc)
        {
            owner.push((crtc, i));
        }
    }
    for &i in &placed {
        if !owner.iter().any(|(_, o)| *o == i) {
            let ok = augment(candidates, &fixed, &mut owner, &mut Vec::new(), i);
            debug_assert!(ok, "a connector that could be placed was not");
        }
    }

    let mut result = Assignment::default();
    for (i, c) in candidates.iter().enumerate() {
        match owner.iter().find(|(_, o)| *o == i) {
            Some((crtc, _)) => result.assigned.push((c.connector, *crtc)),
            None => result.left_out.push(c.connector),
        }
    }
    result
}

/// The CRTCs a candidate tries, in order: its current one first.
fn preference(c: &CrtcCandidate) -> impl Iterator<Item = ObjectId> + '_ {
    c.current
        .filter(|crtc| c.possible.contains(crtc))
        .into_iter()
        .chain(
            c.possible
                .iter()
                .copied()
                .filter(move |p| Some(*p) != c.current),
        )
}

/// Kuhn's augmenting path: gives candidate `i` a CRTC, moving candidates
/// placed in this round (not fixed ones) if that frees one. Returns
/// whether `i` got one.
fn augment(
    candidates: &[CrtcCandidate],
    fixed: &[bool],
    owner: &mut Vec<(ObjectId, usize)>,
    visited: &mut Vec<ObjectId>,
    i: usize,
) -> bool {
    // A free CRTC in order of preference first: a connector keeps its
    // current routing when it can, before anything is moved.
    for crtc in preference(&candidates[i]) {
        if !visited.contains(&crtc) && !owner.iter().any(|(o, _)| *o == crtc) {
            owner.push((crtc, i));
            return true;
        }
    }
    for crtc in preference(&candidates[i]) {
        if visited.contains(&crtc) {
            continue;
        }
        visited.push(crtc);
        let Some(&(_, holder)) = owner.iter().find(|(o, _)| *o == crtc) else {
            continue;
        };
        if fixed[holder] {
            continue;
        }
        // Move the holder elsewhere, then take its CRTC.
        owner.retain(|(o, _)| *o != crtc);
        if augment(candidates, fixed, owner, visited, holder) {
            owner.push((crtc, i));
            return true;
        }
        owner.push((crtc, holder));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(connector: ObjectId, possible: &[ObjectId]) -> CrtcCandidate {
        CrtcCandidate {
            connector,
            possible: possible.to_vec(),
            driven: None,
            current: None,
        }
    }

    #[test]
    fn every_monitor_gets_a_crtc_in_order() {
        let a = assign_crtcs(&[c(1, &[40, 41, 42]), c(2, &[40, 41, 42])]);
        assert_eq!(a.assigned, vec![(1, 40), (2, 41)]);
        assert!(a.left_out.is_empty());
        assert_eq!(a.crtc(2), Some(41));
        assert_eq!(a.crtc(3), None);
        assert_eq!(assign_crtcs(&[]), Assignment::default());
    }

    #[test]
    fn keeps_the_routing_found() {
        // The previous master drove connector 2 with CRTC 40.
        let mut two = c(2, &[40, 41]);
        two.current = Some(40);
        let a = assign_crtcs(&[c(1, &[40, 41]), two.clone()]);
        assert_eq!(a.assigned, vec![(1, 41), (2, 40)]);
        // A current CRTC the connector cannot use is ignored.
        two.current = Some(99);
        let a = assign_crtcs(&[c(1, &[40, 41]), two]);
        assert_eq!(a.assigned, vec![(1, 40), (2, 41)]);
        // The routing found never costs an earlier connector its place:
        // both can only use 40, which drives connector 2 now.
        let mut two = c(2, &[40]);
        two.current = Some(40);
        let a = assign_crtcs(&[c(1, &[40]), two]);
        assert_eq!(a.assigned, vec![(1, 40)]);
        assert_eq!(a.left_out, vec![2]);
        // ...but where both fit, the routing found stays.
        let mut two = c(2, &[40, 41]);
        two.current = Some(40);
        let a = assign_crtcs(&[c(1, &[40, 41]), two, c(3, &[41])]);
        assert_eq!(a.assigned, vec![(1, 41), (2, 40)]);
        assert_eq!(a.left_out, vec![3]);
    }

    #[test]
    fn never_moves_a_driven_output() {
        // Connector 2 is driven on CRTC 40; connector 1 (earlier, just
        // plugged in) can only use 40: it waits.
        let mut two = c(2, &[40, 41]);
        two.driven = Some(40);
        let a = assign_crtcs(&[c(1, &[40]), two.clone()]);
        assert_eq!(a.assigned, vec![(2, 40)]);
        assert_eq!(a.left_out, vec![1]);
        // Its current KMS CRTC does not matter once limen drives it.
        two.current = Some(41);
        let a = assign_crtcs(&[c(1, &[40, 41]), two]);
        assert_eq!(a.assigned, vec![(1, 41), (2, 40)]);
    }

    #[test]
    fn more_monitors_than_crtcs() {
        let all = [40, 41];
        let a = assign_crtcs(&[c(1, &all), c(2, &all), c(3, &all)]);
        assert_eq!(a.assigned, vec![(1, 40), (2, 41)]);
        assert_eq!(a.left_out, vec![3]);
        // Connector 1 unplugged: its CRTC goes to the one that waited, and
        // connector 2 keeps its own.
        let mut two = c(2, &all);
        two.driven = Some(41);
        let a = assign_crtcs(&[two, c(3, &all)]);
        assert_eq!(a.assigned, vec![(2, 41), (3, 40)]);
    }

    #[test]
    fn shared_limited_crtcs() {
        // Connector 1 can use both CRTCs, connector 2 only the first: 1
        // moves to the second so that both are driven.
        let a = assign_crtcs(&[c(1, &[40, 41]), c(2, &[40])]);
        assert_eq!(a.assigned, vec![(1, 41), (2, 40)]);
        // A chain: 3 can only use 42, which 2 took; 2 moves to 41, which 1
        // took; 1 moves to 40.
        let a = assign_crtcs(&[c(1, &[41, 40]), c(2, &[42, 41]), c(3, &[42])]);
        assert_eq!(a.assigned, vec![(1, 40), (2, 41), (3, 42)]);
        // Two connectors that can only use one CRTC: the first wins.
        let a = assign_crtcs(&[c(1, &[40]), c(2, &[40]), c(3, &[40, 41])]);
        assert_eq!(a.assigned, vec![(1, 40), (3, 41)]);
        assert_eq!(a.left_out, vec![2]);
        // A connector with no CRTC at all.
        let a = assign_crtcs(&[c(1, &[])]);
        assert_eq!(a.left_out, vec![1]);
    }

    #[test]
    fn a_driven_crtc_claimed_twice_goes_to_the_first() {
        // Never the case in a consistent state; the second is placed anew.
        let mut one = c(1, &[40, 41]);
        one.driven = Some(40);
        let mut two = c(2, &[40, 41]);
        two.driven = Some(40);
        let a = assign_crtcs(&[one, two]);
        assert_eq!(a.assigned, vec![(1, 40), (2, 41)]);
    }
}
