//! Single-producer single-consumer ring buffer used between the gateway and
//! the engine thread. The lock-free implementation lands in a later phase.

/// Rounds a requested capacity up to the next power of two, the shape the
/// ring requires so that index wrapping is a mask instead of a modulo.
#[must_use]
pub const fn ring_capacity(requested: usize) -> usize {
    if requested <= 1 {
        1
    } else {
        requested.next_power_of_two()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_is_power_of_two() {
        assert_eq!(ring_capacity(0), 1);
        assert_eq!(ring_capacity(1000), 1024);
        assert_eq!(ring_capacity(1024), 1024);
    }
}
