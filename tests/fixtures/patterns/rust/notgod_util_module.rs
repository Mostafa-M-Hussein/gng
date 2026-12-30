//! NEGATIVE (god-object near-miss): MathUtils has MANY methods but ZERO fields
//! and no state/coupling — a stateless pure-function bag. Not a god object.

pub struct MathUtils;

impl MathUtils {
    pub fn add(a: i64, b: i64) -> i64 { a + b }
    pub fn sub(a: i64, b: i64) -> i64 { a - b }
    pub fn mul(a: i64, b: i64) -> i64 { a * b }
    pub fn div(a: i64, b: i64) -> i64 { a / b }
    pub fn rem(a: i64, b: i64) -> i64 { a % b }
    pub fn gcd(a: i64, b: i64) -> i64 { if b == 0 { a } else { Self::gcd(b, a % b) } }
    pub fn lcm(a: i64, b: i64) -> i64 { a / Self::gcd(a, b) * b }
    pub fn abs(a: i64) -> i64 { a.abs() }
    pub fn min(a: i64, b: i64) -> i64 { a.min(b) }
    pub fn max(a: i64, b: i64) -> i64 { a.max(b) }
    pub fn clamp(v: i64, lo: i64, hi: i64) -> i64 { v.max(lo).min(hi) }
    pub fn sign(a: i64) -> i64 { a.signum() }
    pub fn pow(base: i64, exp: u32) -> i64 { base.pow(exp) }
    pub fn is_even(a: i64) -> bool { a % 2 == 0 }
    pub fn is_prime(n: u64) -> bool { n > 1 && (2..n).all(|d| n % d != 0) }
    pub fn factorial(n: u64) -> u64 { (1..=n).product() }
    pub fn fib(n: u32) -> u64 { (0..n).fold((0u64, 1u64), |(a, b), _| (b, a + b)).0 }
}
