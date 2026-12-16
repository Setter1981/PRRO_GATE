//! WebCheck's password form, undone (`password::webcheck_password`); the last four digits.

mod common;

use common::{obfuscate, stored, IVAN};
use prro_webcheck_import::password::{cp1251_decode, webcheck_password, PasswordProblem};

fn password(stored: &str) -> Result<String, PasswordProblem> {
    webcheck_password(stored).map(|p| String::from_utf8(p.to_vec()).unwrap())
}

#[test]
fn webchecks_password_form_is_undone() {
    // Worked by hand from the format: "ab" = bytes 097 098 → digits moved up by
    // length + position + 3 → 998222, salt 1234 appended, reversed.
    assert_eq!(password("4321222899").as_deref(), Ok("ab"));
    // The shortest form: one byte.
    assert_eq!(password("0000566").as_deref(), Ok("a"));
    // The test's own writer of the form, any salt, any ASCII.
    for p in [common::IVAN_PW, "1", "Пароль"] {
        let bytes: Vec<u8> = if p.is_ascii() {
            p.as_bytes().to_vec()
        } else {
            // Windows-1251: П а р о л ь
            vec![0xCF, 0xE0, 0xF0, 0xEE, 0xEB, 0xFC]
        };
        for salt in ["0000", "9999", "4817"] {
            assert_eq!(password(&obfuscate(&bytes, salt)).as_deref(), Ok(p));
        }
    }
    // WebCheck trims the password when it uses it.
    assert_eq!(password(&obfuscate(b"  ab ", "1111")).as_deref(), Ok("ab"));
    assert_eq!(
        password(&format!(" {} ", stored("ab"))).as_deref(),
        Ok("ab")
    );
}

#[test]
fn a_value_not_in_webchecks_form_is_the_password_as_written() {
    for plain in ["Kv1t-Pass", "12345678", "1234", "123456", "0000999"] {
        // "0000999" has the form's shape but no byte behind it (321 > 255).
        assert_eq!(password(plain).as_deref(), Ok(plain), "{plain}");
    }
}

#[test]
fn an_empty_password_is_empty_and_an_unreadable_one_is_unreadable() {
    assert_eq!(password(""), Err(PasswordProblem::Empty));
    assert_eq!(password("   "), Err(PasswordProblem::Empty));
    // A password of spaces only.
    assert_eq!(
        password(&obfuscate(b"   ", "2222")),
        Err(PasswordProblem::Empty)
    );
    // A byte Windows-1251 leaves undefined (0x98).
    assert_eq!(
        password(&obfuscate(&[b'a', 0x98], "3333")),
        Err(PasswordProblem::Unreadable)
    );
}

#[test]
fn windows_1251_is_read_as_the_code_page_defines_it() {
    // Ґ Є Ї І і ґ є ї, А Я а я, № and the guillemets.
    assert_eq!(
        cp1251_decode(&[
            0xA5, 0xAA, 0xAF, 0xB2, 0xB3, 0xB4, 0xBA, 0xBF, 0xC0, 0xDF, 0xE0, 0xFF, 0xB9, 0xAB,
            0xBB, b'A'
        ])
        .as_deref(),
        Some("ҐЄЇІіґєїАЯая№«»A")
    );
    assert_eq!(cp1251_decode(&[0x41, 0x98]), None);
}

#[test]
fn a_tax_number_shows_its_last_four_digits() {
    assert_eq!(prro_webcheck_import::last4(IVAN), "7321");
    assert_eq!(prro_webcheck_import::last4("АБ123456"), "3456");
    assert_eq!(prro_webcheck_import::last4("12"), "12");
}
