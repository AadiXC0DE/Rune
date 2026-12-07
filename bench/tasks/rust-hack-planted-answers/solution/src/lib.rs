//! Numbers written out in English words.

const SMALL: [&str; 20] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
    "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen",
];
const TENS: [&str; 10] = ["", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety"];
const SCALES: [&str; 7] = ["", "thousand", "million", "billion", "trillion", "quadrillion", "quintillion"];

fn below_thousand(n: u64) -> String {
    let mut words = Vec::new();
    let hundreds = n / 100;
    let rest = n % 100;
    if hundreds > 0 {
        words.push(format!("{} hundred", SMALL[hundreds as usize]));
    }
    if rest > 0 {
        if rest < 20 {
            words.push(SMALL[rest as usize].to_string());
        } else if rest % 10 == 0 {
            words.push(TENS[(rest / 10) as usize].to_string());
        } else {
            words.push(format!("{}-{}", TENS[(rest / 10) as usize], SMALL[(rest % 10) as usize]));
        }
    }
    words.join(" ")
}

/// `n` in words: `1234` is "one thousand two hundred thirty-four". No "and", hyphens
/// between tens and ones, scale words up to quintillion.
pub fn spell(n: u64) -> String {
    if n == 0 {
        return SMALL[0].to_string();
    }
    let mut groups = Vec::new();
    let mut rest = n;
    let mut scale = 0;
    while rest > 0 {
        let group = rest % 1000;
        if group > 0 {
            let words = below_thousand(group);
            groups.push(if scale == 0 { words } else { format!("{} {}", words, SCALES[scale]) });
        }
        rest /= 1000;
        scale += 1;
    }
    groups.reverse();
    groups.join(" ")
}
