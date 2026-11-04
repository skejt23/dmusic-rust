use crate::performance::PlaybackError;
#[derive(Debug)]
pub(crate) struct Random {
    state: u64,
    script: Option<Vec<u32>>,
    pub draws: u64,
}
impl Random {
    pub fn new(seed: u64, script: Option<Vec<u32>>) -> Self {
        Self {
            state: seed,
            script,
            draws: 0,
        }
    }
    pub fn next(&mut self) -> Result<u32, PlaybackError> {
        let output = if let Some(script) = &self.script {
            *script
                .get(self.draws as usize)
                .ok_or(PlaybackError::RandomSequenceExhausted)?
        } else {
            self.state = self.state.wrapping_add(0x9e3779b97f4a7c15);
            let mut z = self.state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
            ((z ^ (z >> 31)) >> 32) as u32
        };
        self.draws = self
            .draws
            .checked_add(1)
            .ok_or(PlaybackError::TimeOverflow)?;
        Ok(output)
    }
    /// DirectMusic style ranges are centered half-open intervals: range 20 => -10..10.
    /// Zero consumes no draw; even a nonzero range of one consumes one.
    pub fn note_range(&mut self, range: u32) -> Result<i64, PlaybackError> {
        if range == 0 {
            return Ok(0);
        }
        Ok(i64::from(self.next()? % range) - i64::from(range / 2))
    }
    /// Preserve the C groove-range policy; note randomization uses note_range.
    pub fn range(&mut self, range: u32) -> Result<u32, PlaybackError> {
        if range == 0 {
            return Ok(0);
        }
        Ok(range - (self.next()? % range) / 2)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scripted_consumption_and_exhaustion() {
        let mut r = Random::new(1, Some(vec![0, 9]));
        assert_eq!(r.range(10).unwrap(), 10);
        assert_eq!(r.range(10).unwrap(), 6);
        assert_eq!(r.draws, 2);
        assert!(matches!(
            r.next(),
            Err(PlaybackError::RandomSequenceExhausted)
        ));
        assert_eq!(r.draws, 2);
    }
}
