//! Bounded unsigned work registers for the exact clock. Safe Rust only.
//! Backing storage is fixed after construction; logical lengths do not allocate.
#![forbid(unsafe_code)]
use crate::performance::PlaybackError;
use std::cmp::Ordering;

pub(super) const REGISTERS: usize = 16;

pub(super) struct Arena {
    words: Vec<u64>,
    used: [usize; REGISTERS],
    stride: usize,
}
impl Arena {
    pub fn new(bits: usize) -> Self {
        let stride = bits / 64 + 4;
        Self {
            words: vec![0; REGISTERS * stride],
            used: [0; REGISTERS],
            stride,
        }
    }
    pub fn limb(&self, register: usize, index: usize) -> u64 {
        if index < self.used[register] {
            self.words[register * self.stride + index]
        } else {
            0
        }
    }
    fn write(&mut self, register: usize, index: usize, value: u64) -> Result<(), PlaybackError> {
        if index >= self.stride {
            return Err(PlaybackError::TimeOverflow);
        }
        self.words[register * self.stride + index] = value;
        Ok(())
    }
    pub fn clear(&mut self, register: usize) {
        self.used[register] = 0;
    }
    pub fn put(&mut self, register: usize, value: u128) {
        let start = register * self.stride;
        self.words[start] = value as u64;
        self.words[start + 1] = (value >> 64) as u64;
        self.used[register] = if value >> 64 != 0 {
            2
        } else {
            usize::from(value != 0)
        };
    }
    pub fn copy(&mut self, destination: usize, source: usize) {
        if destination != source {
            let n = self.used[source];
            self.words.copy_within(
                source * self.stride..source * self.stride + n,
                destination * self.stride,
            );
            self.used[destination] = n;
        }
    }
    pub fn copy_external(&mut self, destination: usize, other: &Self, source: usize) {
        let n = other.used[source];
        self.words[destination * self.stride..destination * self.stride + n]
            .copy_from_slice(&other.words[source * other.stride..source * other.stride + n]);
        self.used[destination] = n;
    }
    fn normalize(&mut self, register: usize) {
        while self.used[register] != 0 && self.limb(register, self.used[register] - 1) == 0 {
            self.used[register] -= 1;
        }
    }
    pub fn bits(&self, register: usize) -> usize {
        let n = self.used[register];
        if n == 0 {
            0
        } else {
            (n - 1) * 64 + 64 - self.limb(register, n - 1).leading_zeros() as usize
        }
    }
    pub fn is_zero(&self, register: usize) -> bool {
        self.used[register] == 0
    }
    pub fn compare(&self, a: usize, b: usize) -> Ordering {
        match self.used[a].cmp(&self.used[b]) {
            Ordering::Equal => {
                for i in (0..self.used[a]).rev() {
                    let order = self.limb(a, i).cmp(&self.limb(b, i));
                    if order != Ordering::Equal {
                        return order;
                    }
                }
                Ordering::Equal
            }
            order => order,
        }
    }
    pub fn add(&mut self, destination: usize, a: usize, b: usize) -> Result<(), PlaybackError> {
        let n = self.used[a].max(self.used[b]);
        let mut carry = false;
        for i in 0..n {
            let (v, c1) = self.limb(a, i).overflowing_add(self.limb(b, i));
            let (v, c2) = v.overflowing_add(u64::from(carry));
            self.write(destination, i, v)?;
            carry = c1 || c2;
        }
        if carry {
            self.write(destination, n, 1)?;
        }
        self.used[destination] = n + usize::from(carry);
        Ok(())
    }
    pub fn subtract(
        &mut self,
        destination: usize,
        a: usize,
        b: usize,
    ) -> Result<(), PlaybackError> {
        if self.compare(a, b) == Ordering::Less {
            return Err(PlaybackError::TimeOverflow);
        }
        let n = self.used[a];
        let mut borrow = false;
        for i in 0..n {
            let (v, b1) = self.limb(a, i).overflowing_sub(self.limb(b, i));
            let (v, b2) = v.overflowing_sub(u64::from(borrow));
            self.write(destination, i, v)?;
            borrow = b1 || b2;
        }
        if borrow {
            return Err(PlaybackError::TimeOverflow);
        }
        self.used[destination] = n;
        self.normalize(destination);
        Ok(())
    }
    pub fn multiply_u64(
        &mut self,
        destination: usize,
        source: usize,
        factor: u64,
    ) -> Result<(), PlaybackError> {
        if factor == 0 {
            self.clear(destination);
            return Ok(());
        }
        let n = self.used[source];
        let mut carry = 0u128;
        for i in 0..n {
            let value = u128::from(self.limb(source, i)) * u128::from(factor) + carry;
            self.write(destination, i, value as u64)?;
            carry = value >> 64;
        }
        if carry != 0 {
            self.write(destination, n, carry as u64)?;
        }
        self.used[destination] = n + usize::from(carry != 0);
        self.normalize(destination);
        Ok(())
    }
    pub fn multiply_u128(
        &mut self,
        destination: usize,
        source: usize,
        factor: u128,
    ) -> Result<(), PlaybackError> {
        if factor >> 64 == 0 {
            return self.multiply_u64(destination, source, factor as u64);
        }
        if destination == source {
            return Err(PlaybackError::TimeOverflow);
        }
        let n = self.used[source];
        if n == 0 {
            self.clear(destination);
            return Ok(());
        }
        if n + 2 > self.stride {
            return Err(PlaybackError::TimeOverflow);
        }
        let factors = [factor as u64, (factor >> 64) as u64];
        let mut carry = 0u128;
        for i in 0..n + 2 {
            let mut low = u128::from(carry as u64);
            let mut high = carry >> 64;
            for (shift, scalar) in factors.into_iter().enumerate() {
                if i >= shift {
                    let product = u128::from(self.limb(source, i - shift)) * u128::from(scalar);
                    low += u128::from(product as u64);
                    high += product >> 64;
                }
            }
            self.write(destination, i, low as u64)?;
            carry = high + (low >> 64);
        }
        if carry != 0 {
            return Err(PlaybackError::TimeOverflow);
        }
        self.used[destination] = n + 2;
        self.normalize(destination);
        Ok(())
    }
    pub fn remainder_small(&self, source: usize, divisor: u128) -> Result<u128, PlaybackError> {
        if divisor == 0 || divisor > (1u128 << 96) {
            return Err(PlaybackError::TimeOverflow);
        }
        let mut remainder = 0u128;
        for i in (0..self.used[source]).rev() {
            let word = self.limb(source, i);
            remainder = ((remainder << 32) | u128::from(word >> 32)) % divisor;
            remainder = ((remainder << 32) | u128::from(word as u32)) % divisor;
        }
        Ok(remainder)
    }
    pub fn divide_small_exact(
        &mut self,
        destination: usize,
        source: usize,
        divisor: u128,
    ) -> Result<(), PlaybackError> {
        if divisor == 0 || divisor > (1u128 << 96) {
            return Err(PlaybackError::TimeOverflow);
        }
        let n = self.used[source];
        let mut remainder = 0u128;
        for i in (0..n).rev() {
            let word = self.limb(source, i);
            let hi = (remainder << 32) | u128::from(word >> 32);
            let qhi = hi / divisor;
            remainder = hi % divisor;
            let lo = (remainder << 32) | u128::from(word as u32);
            let qlo = lo / divisor;
            remainder = lo % divisor;
            self.write(destination, i, ((qhi as u64) << 32) | qlo as u64)?;
        }
        if remainder != 0 {
            return Err(PlaybackError::TimeOverflow);
        }
        self.used[destination] = n;
        self.normalize(destination);
        Ok(())
    }
    fn shifted_limb(&self, source: usize, index: usize, shift: usize) -> u64 {
        let words = shift / 64;
        let bits = shift % 64;
        if index < words {
            return 0;
        }
        let i = index - words;
        let low = self.limb(source, i) << bits;
        if bits != 0 && i != 0 {
            low | (self.limb(source, i - 1) >> (64 - bits))
        } else {
            low
        }
    }
    fn shifted_len(&self, source: usize, shift: usize) -> usize {
        if self.is_zero(source) {
            0
        } else {
            (self.bits(source) + shift).div_ceil(64)
        }
    }
    fn compare_shift(&self, shifted: usize, shift: usize, other: usize) -> Ordering {
        let n = self.shifted_len(shifted, shift).max(self.used[other]);
        for i in (0..n).rev() {
            let order = self
                .shifted_limb(shifted, i, shift)
                .cmp(&self.limb(other, i));
            if order != Ordering::Equal {
                return order;
            }
        }
        Ordering::Equal
    }
    fn subtract_shift(
        &mut self,
        destination: usize,
        shifted: usize,
        shift: usize,
    ) -> Result<(), PlaybackError> {
        let n = self.used[destination];
        let mut borrow = false;
        for i in 0..n {
            let (v, b1) = self
                .limb(destination, i)
                .overflowing_sub(self.shifted_limb(shifted, i, shift));
            let (v, b2) = v.overflowing_sub(u64::from(borrow));
            self.write(destination, i, v)?;
            borrow = b1 || b2;
        }
        if borrow {
            return Err(PlaybackError::TimeOverflow);
        }
        self.normalize(destination);
        Ok(())
    }
    pub fn divide_remainder_u128(
        &mut self,
        source: usize,
        divisor: usize,
        remainder: usize,
    ) -> Result<u128, PlaybackError> {
        if self.is_zero(divisor) || source == divisor || remainder == divisor {
            return Err(PlaybackError::TimeOverflow);
        }
        if self.compare_shift(divisor, 128, source) != Ordering::Greater {
            return Err(PlaybackError::TimeOverflow);
        }
        self.copy(remainder, source);
        let mut quotient = 0u128;
        for shift in (0..128).rev() {
            if self.compare_shift(divisor, shift, remainder) != Ordering::Greater {
                self.subtract_shift(remainder, divisor, shift)?;
                quotient |= 1u128 << shift;
            }
        }
        Ok(quotient)
    }
    pub fn compare_terms(&self, terms: &[Term]) -> Ordering {
        let mut carries = [0u128; 2];
        let mut order = Ordering::Equal;
        // A product needs one carry word; a sum of at most five such products
        // needs at most one more. Iterate actual logical extent, not capacity.
        debug_assert!(terms.len() <= 5);
        let end = terms
            .iter()
            .filter(|term| term.factor != 0 && !self.is_zero(term.register))
            .map(|term| self.used[term.register] + term.shift + 2)
            .max()
            .unwrap_or(0);
        for i in 0..end {
            let mut low = [u128::from(carries[0] as u64), u128::from(carries[1] as u64)];
            let mut high = [carries[0] >> 64, carries[1] >> 64];
            for term in terms {
                if i < term.shift {
                    continue;
                }
                let product =
                    u128::from(self.limb(term.register, i - term.shift)) * u128::from(term.factor);
                let side = usize::from(term.negative);
                low[side] += u128::from(product as u64);
                high[side] += product >> 64;
            }
            let digits = [low[0] as u64, low[1] as u64];
            if digits[0] != digits[1] {
                order = digits[0].cmp(&digits[1]);
            }
            carries = [high[0] + (low[0] >> 64), high[1] + (low[1] >> 64)];
        }
        // Valid clock coefficients use at most C+87 bits and at most a 128-bit
        // scalar. The C+256 arena guard exhausts both carries exactly.
        debug_assert_eq!(carries, [0, 0]);
        order
    }
    pub fn as_u128(&self, register: usize) -> Option<u128> {
        (self.used[register] <= 2).then(|| {
            u128::from(self.limb(register, 0)) | (u128::from(self.limb(register, 1)) << 64)
        })
    }
    #[cfg(test)]
    pub fn small(&self, register: usize) -> Option<u128> {
        self.as_u128(register)
    }
    #[cfg(test)]
    pub fn digits(&self, register: usize) -> Vec<u64> {
        (0..self.used[register])
            .map(|i| self.limb(register, i))
            .collect()
    }
    #[cfg(test)]
    pub fn backing_bytes(&self) -> usize {
        self.words.capacity() * std::mem::size_of::<u64>()
    }
}
#[derive(Clone, Copy)]
pub(super) struct Term {
    pub register: usize,
    pub factor: u64,
    pub shift: usize,
    pub negative: bool,
}
pub(super) fn gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}
