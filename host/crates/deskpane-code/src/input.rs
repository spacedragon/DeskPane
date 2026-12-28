use crate::Invalid;
use rand::{rngs::OsRng, RngCore};
use zeroize::{ZeroizeOnDrop, Zeroizing};

// Same quasigroup as deploy/directory/src/number.js.
const DAMM: [&[u8; 10]; 10] = [
    b"0317598642",
    b"7092154863",
    b"4206871359",
    b"1750983426",
    b"6123045978",
    b"3674209581",
    b"5869720134",
    b"8945362017",
    b"9438617205",
    b"2581436790",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Number([u8; 9]);

impl Number {
    /// Wire form. Separators are valid only at the user input boundary.
    pub fn canonical(s: &str) -> Result<Self, Invalid> {
        let bytes: [u8; 9] = s.as_bytes().try_into().map_err(|_| Invalid)?;
        if bytes[0] == b'0' || !bytes.iter().all(u8::is_ascii_digit) {
            return Err(Invalid);
        }
        let check = bytes.iter().fold(0, |state, b| {
            DAMM[state as usize][(b - b'0') as usize] - b'0'
        });
        if check != 0 {
            return Err(Invalid);
        }
        Ok(Self(bytes))
    }
    pub fn parse(s: &str) -> Result<Self, Invalid> {
        Self::canonical(&compact(s)?)
    }
    pub fn digits(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap()
    }
    pub fn grouped(&self) -> String {
        let s = self.digits();
        format!("{} {} {}", &s[..3], &s[3..6], &s[6..])
    }
}

fn compact(s: &str) -> Result<Zeroizing<String>, Invalid> {
    if s.len() > 64 || !s.is_ascii() {
        return Err(Invalid);
    }
    let mut out = Zeroizing::new(String::with_capacity(s.len()));
    out.extend(s.chars().filter(|c| !matches!(c, ' ' | '-')));
    Ok(out)
}

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

#[derive(ZeroizeOnDrop)]
pub struct Code(pub(super) [u8; 6]);

impl Code {
    pub fn parse(s: &str) -> Result<Self, Invalid> {
        let input = compact(s)?;
        let mut code = Self(input.as_bytes().try_into().map_err(|_| Invalid)?);
        for b in &mut code.0 {
            *b = match b.to_ascii_uppercase() {
                b'O' => b'0',
                b'I' | b'L' => b'1',
                c if ALPHABET.contains(&c) => c,
                _ => return Err(Invalid),
            };
        }
        if code.0.iter().all(u8::is_ascii_digit) {
            return Err(Invalid);
        }
        Ok(code)
    }

    pub fn generate() -> Self {
        let mut code = Self([0; 6]);
        loop {
            OsRng.fill_bytes(&mut code.0);
            for b in &mut code.0 {
                *b = ALPHABET[(*b & 31) as usize];
            }
            if code.0.iter().any(u8::is_ascii_alphabetic) {
                return code;
            }
        }
    }

    /// For display only. The caller must also clear any UI copies.
    pub fn grouped(&self) -> Zeroizing<String> {
        let mut s = Zeroizing::new(String::with_capacity(7));
        let text = std::str::from_utf8(&self.0).unwrap();
        s.push_str(&text[..3]);
        s.push('-');
        s.push_str(&text[3..]);
        s
    }
}
