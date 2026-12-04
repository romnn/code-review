//! The assignment problem: matching rows to columns of a square cost matrix at the least total
//! cost, by the Kuhn-Munkres (Hungarian) algorithm with potentials, in `O(n³)`.

/// For each row of the `size` by `size` matrix `cost`, stored row by row, its column in an
/// assignment of the least total cost.
pub(crate) fn solve(cost: &[f64], size: usize) -> Vec<usize> {
    let cell = |row: usize, column: usize| {
        cost.get(row * size + column)
            .copied()
            .unwrap_or(f64::INFINITY)
    };
    // Potentials of rows and columns, and each column's row, all counted from 1; row and column
    // 0 stand for the row being added.
    let mut row_potential = vec![0.0; size + 1];
    let mut column_potential = vec![0.0; size + 1];
    let mut row_of = vec![0; size + 1];
    let mut previous = vec![0; size + 1];
    for row in 1..=size {
        set(&mut row_of, 0, row);
        let mut column = 0;
        let mut slack = vec![f64::INFINITY; size + 1];
        let mut visited = vec![false; size + 1];
        // Grow a tree of tight edges from the new row until it reaches a free column.
        loop {
            set(&mut visited, column, true);
            let current = get(&row_of, column);
            let mut delta = f64::INFINITY;
            let mut next = 0;
            for candidate in 1..=size {
                if get(&visited, candidate) {
                    continue;
                }
                let reduced = cell(current - 1, candidate - 1)
                    - get(&row_potential, current)
                    - get(&column_potential, candidate);
                if reduced < get(&slack, candidate) {
                    set(&mut slack, candidate, reduced);
                    set(&mut previous, candidate, column);
                }
                if get(&slack, candidate) < delta {
                    delta = get(&slack, candidate);
                    next = candidate;
                }
            }
            if next == 0 {
                break;
            }
            for other in 0..=size {
                if get(&visited, other) {
                    let tree_row = get(&row_of, other);
                    add(&mut row_potential, tree_row, delta);
                    add(&mut column_potential, other, -delta);
                } else {
                    add(&mut slack, other, -delta);
                }
            }
            column = next;
            if get(&row_of, column) == 0 {
                break;
            }
        }
        // Flip the path from the free column back to the new row.
        while column != 0 {
            let before = get(&previous, column);
            let row = get(&row_of, before);
            set(&mut row_of, column, row);
            column = before;
        }
    }
    let mut column_of = vec![0; size];
    for column in 1..=size {
        let row = get(&row_of, column);
        if row > 0 {
            set(&mut column_of, row - 1, column - 1);
        }
    }
    column_of
}

fn get<T: Copy + Default>(values: &[T], index: usize) -> T {
    values.get(index).copied().unwrap_or_default()
}

fn add(values: &mut [f64], index: usize, delta: f64) {
    if let Some(slot) = values.get_mut(index) {
        *slot += delta;
    }
}

fn set<T>(values: &mut [T], index: usize, value: T) {
    if let Some(slot) = values.get_mut(index) {
        *slot = value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn total(cost: &[f64], size: usize, columns: &[usize]) -> f64 {
        columns
            .iter()
            .enumerate()
            .map(|(row, column)| cost[row * size + column])
            .sum()
    }

    /// The least total over every permutation, to check the solver against.
    fn brute(cost: &[f64], size: usize) -> f64 {
        fn permute(rest: &mut Vec<usize>, chosen: &mut Vec<usize>, best: &mut f64, cost: &[f64]) {
            if rest.is_empty() {
                let size = chosen.len();
                *best = best.min(total(cost, size, chosen));
                return;
            }
            for index in 0..rest.len() {
                let column = rest.remove(index);
                chosen.push(column);
                permute(rest, chosen, best, cost);
                chosen.pop();
                rest.insert(index, column);
            }
        }
        let mut best = f64::INFINITY;
        permute(&mut (0..size).collect(), &mut Vec::new(), &mut best, cost);
        best
    }

    #[test]
    fn it_finds_the_cheapest_assignment() {
        let matrices: [(usize, Vec<f64>); 4] = [
            (1, vec![-3.0]),
            (2, vec![4.0, 1.0, 2.0, 0.0]),
            (3, vec![-1.0, 0.0, 0.0, 0.0, -9.0, -2.0, 0.0, -3.0, 0.0]),
            (
                4,
                vec![
                    9.0, 2.0, 7.0, 8.0, 6.0, 4.0, 3.0, 7.0, 5.0, 8.0, 1.0, 8.0, 7.0, 6.0, 9.0, 4.0,
                ],
            ),
        ];
        for (size, cost) in matrices {
            let columns = solve(&cost, size);
            let mut sorted = columns.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, (0..size).collect::<Vec<_>>(), "a permutation");
            assert!((total(&cost, size, &columns) - brute(&cost, size)).abs() < 1e-9);
        }
    }
}
