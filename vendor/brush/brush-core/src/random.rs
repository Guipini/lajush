//! The numbers of `$RANDOM`.

use std::sync::{Mutex, PoisonError};

/// Makes the numbers of `$RANDOM`, as bash does: after the same seed the same ones.
#[derive(Default)]
pub struct Random {
    /// What the next number is made from, once there was one.
    state: Mutex<Option<State>>,
}

#[derive(Clone, Copy)]
struct State {
    seed: u32,
    last: u32,
}

impl Random {
    /// Starts anew from a seed.
    ///
    /// # Arguments
    ///
    /// * `seed` - The seed.
    pub fn restart(&self, seed: u32) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        *state = Some(State { seed, last: 0 });
    }

    /// Returns the next number, from 0 to 32767; never the same one twice in a row.
    pub fn next_number(&self) -> u32 {
        let mut held = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = held.get_or_insert_with(|| State {
            seed: rand::random(),
            last: 0,
        });
        let last = state.last;
        while state.last == last {
            state.seed = step(state.seed);
            state.last = ((state.seed >> 16) ^ (state.seed & 0xffff)) & 0x7fff;
        }
        let number = state.last;
        drop(held);
        number
    }
}

/// Returns the number after `last` of Park and Miller's "minimal standard" generator.
fn step(last: u32) -> u32 {
    const MODULUS: i64 = 0x7fff_ffff;

    // It can't go on from 0.
    let last = if last == 0 { 123_459_876 } else { last };
    // As in C, where the seed is unsigned and what's made from it is not.
    let (high, low) = (i64::from(last / 127_773), i64::from(last % 127_773));
    let next = 16_807 * low - 2_836 * high;
    let next = if next < 0 { next + MODULUS } else { next };
    u32::try_from(next).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_after_a_seed_are_bash_s() {
        let random = Random::default();
        for _ in 0..2 {
            random.restart(5);
            let numbers = [(); 3].map(|()| random.next_number());
            assert_eq!(numbers, [18498, 29338, 982]);
        }
    }

    #[test]
    fn numbers_without_a_seed_differ() {
        let numbers = [(); 2].map(|()| {
            let random = Random::default();
            [(); 8].map(|()| random.next_number())
        });
        assert_ne!(numbers[0], numbers[1]);
        assert!(numbers.iter().flatten().all(|number| *number < 32768));
    }
}
