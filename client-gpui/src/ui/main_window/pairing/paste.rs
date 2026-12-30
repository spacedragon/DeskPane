//! What users paste into the dialog instead of typing it.
use deskpane_code::{Code, Number};
use zeroize::Zeroizing;

/// The number and the code, from text that contains both or from a link for a
/// temporary visit.
pub(super) fn pasted_codes(text: &str) -> Option<(Number, Zeroizing<String>)> {
    let text = text.trim();
    if text.starts_with("https://") {
        let fragment = text.split_once('#')?.1;
        let value = |name| fragment.split('&').find_map(|part| part.strip_prefix(name));
        return Some((Number::canonical(value("id=")?).ok()?, code(value("key=")?)?));
    }
    // Labels in any language may stand before both.
    let words: Vec<_> = text
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .filter(|word| !word.is_empty())
        .collect();
    let numeric = |word: &&str| word.bytes().all(|b| b.is_ascii_digit() || b == b'-');
    let start = words.iter().position(|word| numeric(&word))?;
    let mut number = String::new();
    let mut rest = words[start..].iter();
    while number.bytes().filter(u8::is_ascii_digit).count() < 9 {
        number += rest.next().filter(|word| numeric(word))?;
    }
    let number = Number::parse(&number).ok()?;
    let code = match rest.as_slice() {
        [.., a, b] if a.len() + b.len() == 6 => code(&[*a, *b].concat())?,
        [.., last] => code(last)?,
        [] => return None,
    };
    Some((number, code))
}

/// As the Host shows it.
fn code(text: &str) -> Option<Zeroizing<String>> {
    Code::parse(text).ok()?;
    let text = Zeroizing::new(text.replace('-', "").to_ascii_uppercase());
    Some(Zeroizing::new(format!("{}-{}", &text[..3], &text[3..])))
}

#[cfg(test)]
mod pairing_tests {
    use super::pasted_codes;

    #[test]
    fn number_and_code_are_found_in_pasted_text_and_links() {
        for text in [
            "482 913 053 K7Q-2MX",
            "482913053 k7q2mx",
            "482-913-053 K7Q 2MX",
            "  短号 482 913 053  码 K7Q-2MX ",
            "Short number: 482 913 053, Code: K7Q-2MX",
            "https://deskpane.app/#id=482913053&key=K7Q2MX",
            "https://deskpane.app/#key=K7Q-2MX&id=482913053",
        ] {
            let (number, code) = pasted_codes(text).expect(text);
            assert_eq!((number.digits(), code.as_str()), ("482913053", "K7Q-2MX"), "{text}");
        }
        for text in [
            "",
            "482 913 053",
            "K7Q-2MX",
            // A wrong check digit, and all-digit input.
            "482 913 054 K7Q-2MX",
            "482 913 053 482 913",
            "https://deskpane.app/#id=482913053",
            "https://deskpane.app/?id=482913053&key=K7Q2MX",
            "123456 192.0.2.7:39450 SHA256 ab",
        ] {
            assert!(pasted_codes(text).is_none(), "{text}");
        }
    }
}
