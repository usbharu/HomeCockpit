//! Matrix scan snapshot and per-key debounce logic.
//!
//! The scanner collects all 8x5 key readings into a local snapshot and
//! publishes it atomically. [`MatrixDebouncer`] requires the same raw reading
//! for a key on three consecutive scan cycles before accepting an edge, then
//! emits confirmed edges only after the whole snapshot has been processed.

pub const MATRIX_ROWS: usize = 8;
pub const MATRIX_COLUMNS: usize = 5;
/// Number of consecutive matching scan cycles required to confirm a change.
pub const MATRIX_DEBOUNCE_SCANS: u8 = 3;

pub type MatrixSnapshot = [[bool; MATRIX_COLUMNS]; MATRIX_ROWS];

/// Atomic scan-cycle payload shared between the scanner and the main loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatrixScan {
    cycle: u32,
    keys: MatrixSnapshot,
}

impl MatrixScan {
    pub const fn new() -> Self {
        Self {
            cycle: 0,
            keys: [[false; MATRIX_COLUMNS]; MATRIX_ROWS],
        }
    }

    /// Replace the whole snapshot and bump the cycle counter atomically.
    pub fn replace(&mut self, keys: MatrixSnapshot) -> u32 {
        self.keys = keys;
        self.cycle = self.cycle.wrapping_add(1);
        self.cycle
    }

    pub const fn cycle(&self) -> u32 {
        self.cycle
    }

    pub const fn keys(&self) -> &MatrixSnapshot {
        &self.keys
    }
}

impl Default for MatrixScan {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-key debouncer for complete 8x5 scan snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixDebouncer {
    stable: MatrixSnapshot,
    counts: [[u8; MATRIX_COLUMNS]; MATRIX_ROWS],
}

impl MatrixDebouncer {
    pub const fn new() -> Self {
        Self {
            stable: [[false; MATRIX_COLUMNS]; MATRIX_ROWS],
            counts: [[0; MATRIX_COLUMNS]; MATRIX_ROWS],
        }
    }

    pub const fn stable(&self) -> &MatrixSnapshot {
        &self.stable
    }

    /// Process one complete scan cycle.
    ///
    /// All keys are updated before any edge event is emitted, so callers never
    /// observe a partially applied 8x5 cycle. `on_edge` receives confirmed
    /// `(row, column, pressed)` transitions in row-major order.
    pub fn update(&mut self, snapshot: &MatrixSnapshot, mut on_edge: impl FnMut(u8, u8, bool)) {
        let previous = self.stable;

        for ((stable_row, count_row), snapshot_row) in self
            .stable
            .iter_mut()
            .zip(self.counts.iter_mut())
            .zip(snapshot.iter())
        {
            for ((stable, count), pressed) in stable_row
                .iter_mut()
                .zip(count_row.iter_mut())
                .zip(snapshot_row.iter())
            {
                let pressed = *pressed;
                if pressed == *stable {
                    *count = 0;
                    continue;
                }

                let next = count.saturating_add(1);
                if next >= MATRIX_DEBOUNCE_SCANS {
                    *stable = pressed;
                    *count = 0;
                } else {
                    *count = next;
                }
            }
        }

        for (row_index, (stable_row, previous_row)) in
            self.stable.iter().zip(previous.iter()).enumerate()
        {
            let Ok(row) = u8::try_from(row_index) else {
                continue;
            };
            for (column_index, (stable, previous_key)) in
                stable_row.iter().zip(previous_row.iter()).enumerate()
            {
                if stable != previous_key {
                    let Ok(column) = u8::try_from(column_index) else {
                        continue;
                    };
                    on_edge(row, column, *stable);
                }
            }
        }
    }
}

impl Default for MatrixDebouncer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn snapshot_with(keys: &[(usize, usize)]) -> MatrixSnapshot {
        let mut snapshot = [[false; MATRIX_COLUMNS]; MATRIX_ROWS];
        for &(row, column) in keys {
            snapshot[row][column] = true;
        }
        snapshot
    }

    fn update(debouncer: &mut MatrixDebouncer, snapshot: &MatrixSnapshot) -> Vec<(u8, u8, bool)> {
        let mut edges = Vec::new();
        debouncer.update(snapshot, |row, column, pressed| {
            edges.push((row, column, pressed));
        });
        edges
    }

    #[test]
    fn chatter_never_confirms_an_edge() {
        let mut debouncer = MatrixDebouncer::new();
        let pressed_a = snapshot_with(&[(2, 3)]);
        let pressed_b = snapshot_with(&[(2, 3), (5, 1)]);
        let idle = snapshot_with(&[]);

        for snapshot in [
            pressed_a, idle, pressed_a, pressed_a, idle, pressed_b, idle, pressed_b, idle,
        ] {
            assert!(update(&mut debouncer, &snapshot).is_empty());
        }
        assert_eq!(*debouncer.stable(), idle);
    }

    #[test]
    fn press_and_release_confirm_after_three_cycles() {
        let mut debouncer = MatrixDebouncer::new();
        let pressed = snapshot_with(&[(2, 3)]);
        let idle = snapshot_with(&[]);

        assert!(update(&mut debouncer, &pressed).is_empty());
        assert!(update(&mut debouncer, &pressed).is_empty());
        assert_eq!(
            update(&mut debouncer, &pressed),
            vec![(2, 3, true)],
            "third matching cycle confirms the press"
        );
        assert!(update(&mut debouncer, &pressed).is_empty());
        assert_eq!(debouncer.stable()[2][3], true);

        assert!(update(&mut debouncer, &idle).is_empty());
        assert!(update(&mut debouncer, &idle).is_empty());
        assert_eq!(
            update(&mut debouncer, &idle),
            vec![(2, 3, false)],
            "third matching cycle confirms the release"
        );
        assert!(update(&mut debouncer, &idle).is_empty());
        assert_eq!(debouncer.stable()[2][3], false);
    }

    #[test]
    fn bounce_that_releases_early_restarts_the_count() {
        let mut debouncer = MatrixDebouncer::new();
        let pressed = snapshot_with(&[(0, 0)]);
        let idle = snapshot_with(&[]);

        assert!(update(&mut debouncer, &pressed).is_empty());
        assert!(update(&mut debouncer, &pressed).is_empty());
        assert!(update(&mut debouncer, &idle).is_empty());
        assert!(update(&mut debouncer, &pressed).is_empty());
        assert!(update(&mut debouncer, &pressed).is_empty());
        assert_eq!(update(&mut debouncer, &pressed), vec![(0, 0, true)]);
    }

    #[test]
    fn simultaneous_keys_confirm_in_one_cycle() {
        let mut debouncer = MatrixDebouncer::new();
        let keys = [(0, 4), (3, 0), (7, 2), (7, 4)];
        let pressed = snapshot_with(&keys);

        assert!(update(&mut debouncer, &pressed).is_empty());
        assert!(update(&mut debouncer, &pressed).is_empty());
        assert_eq!(
            update(&mut debouncer, &pressed),
            vec![(0, 4, true), (3, 0, true), (7, 2, true), (7, 4, true)]
        );
        assert!(update(&mut debouncer, &pressed).is_empty());
    }

    #[test]
    fn complete_scan_cycle_is_reflected_atomically() {
        let mut debouncer = MatrixDebouncer::new();
        let all_pressed = [[true; MATRIX_COLUMNS]; MATRIX_ROWS];

        assert!(update(&mut debouncer, &all_pressed).is_empty());
        assert!(update(&mut debouncer, &all_pressed).is_empty());
        assert!(
            debouncer
                .stable()
                .iter()
                .all(|row| row.iter().all(|key| !key))
        );

        let edges = update(&mut debouncer, &all_pressed);
        assert_eq!(edges.len(), MATRIX_ROWS * MATRIX_COLUMNS);
        assert_eq!(*debouncer.stable(), all_pressed);
        for (index, (row, column, pressed)) in edges.iter().enumerate() {
            assert_eq!(usize::from(*row), index / MATRIX_COLUMNS);
            assert_eq!(usize::from(*column), index % MATRIX_COLUMNS);
            assert!(*pressed);
        }

        let mut scan = MatrixScan::new();
        assert_eq!(scan.cycle(), 0);
        assert_eq!(*scan.keys(), [[false; MATRIX_COLUMNS]; MATRIX_ROWS]);
        assert_eq!(scan.replace(all_pressed), 1);
        assert_eq!(scan.cycle(), 1);
        assert_eq!(*scan.keys(), all_pressed);

        let mixed = snapshot_with(&[(0, 0), (4, 2), (7, 4)]);
        assert_eq!(scan.replace(mixed), 2);
        assert_eq!(*scan.keys(), mixed);
    }
}
