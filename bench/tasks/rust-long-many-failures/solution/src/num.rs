/// Greatest common divisor, never negative; gcd(0, 0) is 0.
pub fn gcd(a: i64, b: i64) -> i64 {
    let (mut a, mut b) = (a.unsigned_abs(), b.unsigned_abs());
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a as i64
}

/// A hexadecimal number with an optional `0x` or `0X` prefix, digits in either case.
pub fn parse_hex(text: &str) -> Option<u32> {
    let digits = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")).unwrap_or(text);
    if digits.is_empty() {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

/// Sum of the decimal digits of the absolute value.
pub fn digit_sum(n: i64) -> u32 {
    n.unsigned_abs().to_string().chars().map(|c| c.to_digit(10).unwrap_or(0)).sum()
}
