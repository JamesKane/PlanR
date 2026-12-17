//! Pure-Rust `no_std` IEEE-754 `f64` math functions and PRNG for `awk`.

use core::f64::consts::{FRAC_PI_2, LN_2, PI};

/// Truncates `x` toward zero (equivalent to `f64::trunc` in `std`).
#[must_use]
pub fn trunc(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32 - 1023;
    if exp < 0 {
        return f64::from_bits(bits & (1u64 << 63));
    }
    if exp >= 52 {
        return x;
    }
    #[allow(clippy::cast_sign_loss)]
    let mask = !((1u64 << (52 - exp as u32)) - 1);
    f64::from_bits(bits & mask)
}

/// Floor toward negative infinity.
#[must_use]
pub fn floor(x: f64) -> f64 {
    let t = trunc(x);
    if x < t { t - 1.0 } else { t }
}

/// Fractional part (`x - trunc(x)`).
#[must_use]
pub fn fract(x: f64) -> f64 {
    if !x.is_finite() {
        return f64::NAN;
    }
    x - trunc(x)
}

/// Square root via IEEE-754 exponent halving + Newton-Raphson.
#[must_use]
pub fn sqrt(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 || x.is_infinite() {
        return x;
    }
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32 - 1023;
    // Normalize subnormals before initial guess.
    let (norm, scale_exp) = if exp == -1023 {
        let s = x * f64::from_bits(0x4350_0000_0000_0000); // * 2^54
        let e = ((s.to_bits() >> 52) & 0x7ff) as i32 - 1023;
        (s, e - 54)
    } else {
        (x, exp)
    };
    let half_exp = scale_exp >> 1;
    let biased = u64::try_from(half_exp + 1023).unwrap_or(1023);
    let mut y = f64::from_bits((biased << 52) | (norm.to_bits() & ((1u64 << 52) - 1)));
    for _ in 0..8 {
        y = f64::midpoint(y, x / y);
    }
    y
}

/// Scales `x` by `2^k` (`ldexp`).
fn ldexp(x: f64, mut k: i32) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x;
    }
    let mut v = x;
    while k > 1023 {
        v *= f64::from_bits(0x7fe0_0000_0000_0000); // 2^1023
        k -= 1023;
    }
    while k < -1022 {
        v *= f64::from_bits(0x0010_0000_0000_0000); // 2^-1022
        k += 1022;
    }
    let scale = f64::from_bits(u64::try_from(k + 1023).unwrap_or(0) << 52);
    v * scale
}

/// Exponential `e^x` using range reduction `x = k*ln(2) + r`, `|r| <= ln(2)/2`.
#[must_use]
pub fn exp(x: f64) -> f64 {
    // Cody-Waite split of ln(2).
    const LN2_HI: f64 = 6.931_471_803_691_238e-1;
    const LN2_LO: f64 = 1.908_214_929_270_587_7e-10;

    if x.is_nan() {
        return f64::NAN;
    }
    if x > 709.782_712_893_384 {
        return f64::INFINITY;
    }
    if x < -745.133_219_101_941_2 {
        return 0.0;
    }

    #[allow(clippy::cast_possible_truncation)]
    let k = floor(x / LN_2 + 0.5) as i32;
    let kf = f64::from(k);
    let r = (x - kf * LN2_HI) - kf * LN2_LO;

    // 13-term Taylor series converges to < 0.5 ulp for |r| <= 0.35.
    let mut term = 1.0;
    let mut sum = 1.0;
    for i in 1..=14 {
        term *= r / f64::from(i);
        sum += term;
    }
    ldexp(sum, k)
}

/// Natural logarithm `ln(x)`.
#[must_use]
#[allow(clippy::many_single_char_names)]
pub fn ln(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return f64::NEG_INFINITY;
    }
    if x.is_infinite() {
        return f64::INFINITY;
    }
    let mut v = x;
    let mut k: i32 = 0;
    if v < f64::from_bits(0x0010_0000_0000_0000) {
        // Subnormal
        v *= f64::from_bits(0x4350_0000_0000_0000);
        k -= 54;
    }
    let bits = v.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32 - 1023;
    k += exp;
    let mut m = f64::from_bits((1023u64 << 52) | (bits & ((1u64 << 52) - 1)));
    // Shift m into [sqrt(0.5), sqrt(2)] so |t| <= 0.1716.
    if m > core::f64::consts::SQRT_2 {
        m *= 0.5;
        k += 1;
    }
    let t = (m - 1.0) / (m + 1.0);
    let t2 = t * t;
    // ln(m) = 2 * (t + t^3/3 + t^5/5 + ...).
    let mut pow_t = t;
    let mut sum = t;
    for d in (3..=21).step_by(2) {
        pow_t *= t2;
        sum += pow_t / f64::from(d);
    }
    2.0 * sum + f64::from(k) * LN_2
}

/// Integer exponentiation (9front `ipow`, `run.c:1081`).
#[must_use]
pub fn ipow(mut base: f64, mut n: i32) -> f64 {
    if n <= 0 {
        return 1.0;
    }
    let mut acc = 1.0;
    while n > 0 {
        if n & 1 != 0 {
            acc *= base;
        }
        n >>= 1;
        if n > 0 {
            base *= base;
        }
    }
    acc
}

/// General power `x^y`.
#[must_use]
#[allow(clippy::float_cmp)]
pub fn pow(x: f64, y: f64) -> f64 {
    if y == 0.0 {
        return 1.0;
    }
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    if x == 1.0 {
        return 1.0;
    }
    if y >= 0.0 && y <= f64::from(i32::MAX) && fract(y) == 0.0 {
        #[allow(clippy::cast_possible_truncation)]
        return ipow(x, y as i32);
    }
    if x == 0.0 {
        return if y > 0.0 { 0.0 } else { f64::INFINITY };
    }
    if x < 0.0 {
        if fract(y) == 0.0 {
            let mag = exp(y * ln(-x));
            let is_odd = fract(y * 0.5) != 0.0;
            return if is_odd { -mag } else { mag };
        }
        return f64::NAN;
    }
    exp(y * ln(x))
}

/// Reduces `x` modulo `2*pi` into `[-pi, pi]` and computes `(sin(x), cos(x))`.
#[allow(clippy::many_single_char_names)]
fn sin_cos_reduced(x: f64) -> (f64, f64) {
    if !x.is_finite() {
        return (f64::NAN, f64::NAN);
    }
    let two_pi = 2.0 * PI;
    let k = floor(x / two_pi + 0.5);
    let mut r = x - k * two_pi;
    // Further reduce to [-pi/4, pi/4] via quadrant.
    #[allow(clippy::cast_possible_truncation)]
    let q = floor(r / FRAC_PI_2 + 0.5) as i32;
    r -= f64::from(q) * FRAC_PI_2;
    let r2 = r * r;
    // Taylor series for sin(r) and cos(r) on |r| <= pi/4 (< 0.786).
    let mut s_term = r;
    let mut s = r;
    let mut c_term = 1.0;
    let mut c = 1.0;
    for i in 1..=9 {
        let k2 = f64::from(2 * i);
        c_term *= -r2 / ((k2 - 1.0) * k2);
        c += c_term;
        s_term *= -r2 / (k2 * (k2 + 1.0));
        s += s_term;
    }
    match q.rem_euclid(4) {
        0 => (s, c),
        1 => (c, -s),
        2 => (-s, -c),
        _ => (-c, s),
    }
}

#[must_use]
pub fn sin(x: f64) -> f64 {
    sin_cos_reduced(x).0
}

#[must_use]
pub fn cos(x: f64) -> f64 {
    sin_cos_reduced(x).1
}

/// `atan(x)` on `|x| <= 1`, reduced to `|t| <= tan(pi/12) ≈ 0.268`.
fn atan_unit(x: f64) -> f64 {
    const SQRT3: f64 = 1.732_050_807_568_877_2;
    const FRAC_PI_6: f64 = core::f64::consts::FRAC_PI_6;
    const TAN_PI_12: f64 = 0.267_949_192_431_122_7;

    let neg = x < 0.0;
    let a = x.abs();
    let (t, offset) = if a > TAN_PI_12 {
        ((SQRT3 * a - 1.0) / (SQRT3 + a), FRAC_PI_6)
    } else {
        (a, 0.0)
    };
    let t2 = t * t;
    let mut term = t;
    let mut sum = t;
    for i in 1..=12 {
        term *= -t2;
        sum += term / f64::from(2 * i + 1);
    }
    let res = sum + offset;
    if neg { -res } else { res }
}

/// `atan(x)` for any finite `x`.
fn atan(x: f64) -> f64 {
    if x.abs() > 1.0 {
        let sign = if x < 0.0 { -1.0 } else { 1.0 };
        sign * FRAC_PI_2 - atan_unit(1.0 / x)
    } else {
        atan_unit(x)
    }
}

/// `atan2(y, x)`.
#[must_use]
pub fn atan2(y: f64, x: f64) -> f64 {
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    if x > 0.0 {
        atan(y / x)
    } else if x < 0.0 {
        if y >= 0.0 { atan(y / x) + PI } else { atan(y / x) - PI }
    } else if y > 0.0 {
        FRAC_PI_2
    } else if y < 0.0 {
        -FRAC_PI_2
    } else {
        0.0
    }
}

/// Deterministic PRNG for `rand()` / `srand()`, returning `[0, 1)`.
#[derive(Debug, Clone)]
pub struct Rng {
    state: u64,
    pub last_seed: f64,
}

impl Rng {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: 1,
            last_seed: 1.0,
        }
    }

    pub fn srand(&mut self, seed: f64) -> f64 {
        let old = self.last_seed;
        self.last_seed = seed;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let s = (seed as i64) as u64;
        self.state = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        old
    }

    pub fn frand(&mut self) -> f64 {
        self.state = self
            .state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let bits = self.state >> 11; // 53 bits
        #[allow(clippy::cast_precision_loss)]
        let v = (bits as f64) * (1.0 / 9_007_199_254_740_992.0);
        v
    }
}

impl Default for Rng {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64, eps: f64) {
        assert!((a - b).abs() <= eps, "expected {b}, got {a} (diff {})", (a - b).abs());
    }

    #[test]
    fn math_matches_std() {
        for &x in &[0.0, 0.25, 1.0, 2.0, 9.0, 1234.5, 1e-12, 1e12] {
            approx(sqrt(x), x.sqrt(), x.sqrt() * 1e-14 + 1e-15);
        }
        for &x in &[-10.0, -1.0, -0.3, 0.0, 0.3, 1.0, 5.0, 20.0] {
            approx(exp(x), x.exp(), x.exp() * 1e-13 + 1e-15);
        }
        for &x in &[1e-6, 0.25, 0.5, 1.0, 1.5, 2.0, 10.0, 1e8] {
            approx(ln(x), x.ln(), 1e-13);
        }
        for &x in &[-10.0, -PI, -1.0, -0.1, 0.0, 0.1, 1.0, FRAC_PI_2, PI, 10.0] {
            approx(sin(x), x.sin(), 1e-13);
            approx(cos(x), x.cos(), 1e-13);
        }
        for &(y, x) in &[
            (0.0, 1.0),
            (1.0, 1.0),
            (1.0, 0.0),
            (1.0, -1.0),
            (-1.0, -1.0),
            (-1.0, 2.0),
        ] {
            approx(atan2(y, x), y.atan2(x), 1e-13);
        }
        approx(pow(2.0, 10.0), 1024.0, 1e-12);
        approx(pow(9.0, 0.5), 3.0, 1e-13);
        approx(pow(-2.0, 3.0), -8.0, 1e-12);
        assert_eq!(trunc(3.9), 3.0);
        assert_eq!(trunc(-3.9), -3.0);
    }
}
