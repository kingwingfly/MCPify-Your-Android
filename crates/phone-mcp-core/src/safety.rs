use std::sync::OnceLock;

use regex::Regex;

use crate::pqc::{hex_encode, hmac_sha384};

/// Immutable Layer 1 exact sensitive packages (financial, banking, securities, password managers, 2FA, Magisk).
pub const HARD_DENIED_PACKAGES: &[&str] = &[
    "com.chinamworld.bocmbci",
    "com.icbc",
    "com.eg.android.AlipayGphone",
    "com.unionpay",
    "com.ccb.longzhifu",
    "com.chinamworld.main",
    "com.android.bankabc",
    "cmb.pb",
    "com.bankcomm.Bankcomm",
    "com.psbc.mbank",
    "com.ecitic.bank.mobile",
    "com.pingan.paces.ccms",
    "com.cib.cibmb",
    "com.spdbccc.app",
    "com.cebbank.mobile.cemb",
    "com.hxb.mobile",
    "com.cmbc.mobile",
    "com.hexin.plat.android",
    "com.eastmoney.android.berlin",
    "com.xueqiu.android",
    "com.x8bit.bitwarden",
    "com.onepassword.android",
    "keepass2android.keepass2android",
    "com.kunzisoft.keepass.free",
    "com.google.android.apps.authenticator2",
    "com.authy.authy",
    "com.topjohnwu.magisk",
];

/// Phone MCP's own helper packages. Never allowed in notification capture rules (to prevent
/// self-capture loops on Bubble/VD notifications), while intentionally NOT in `HARD_DENIED_PACKAGES`
/// so opening an `io.local.vdhost` Bubble on Display 0 does not block Display 0 `get_screen_tree`.
pub const SELF_PACKAGES: &[&str] = &[
    "io.local.vdhost",
    "io.local.phonebridge",
    "io.local.phonecapture",
];

/// Immutable Layer 1 package prefixes.
pub const HARD_DENIED_PREFIXES: &[&str] = &[
    "com.ccb.",
    "com.abchina.",
    "com.bankcomm.",
    "com.icbc.",
    "com.boc.",
    "com.cmbchina.",
    "com.pingan.bank",
    "com.huawei.wallet",
    "com.mipay.wallet",
];

fn wechat_pay_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"com\.tencent\.mm/\.plugin\.(wallet|luckymoney|offline|remittance|collect|fingerprint|honey_pay)")
            .expect("valid wechat pay regex")
    })
}

fn sensitive_activity_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(PayActivity|Cashier|Wallet|Biometric|Password|Passcode|Keyguard|LockScreen|ConfirmDeviceCredential|GrantPermissions|SubSettings.*Security|LoginActivity|VerifyCode|GestureLock)")
            .expect("valid sensitive activity regex")
    })
}

/// Returns true if `pkg` is in the immutable Layer 1 sensitive deny-list.
pub fn is_hard_denied_package(pkg: &str) -> bool {
    let p = pkg.trim();
    if p.is_empty() {
        return false;
    }
    if HARD_DENIED_PACKAGES.contains(&p) {
        return true;
    }
    HARD_DENIED_PREFIXES
        .iter()
        .any(|&prefix| p.starts_with(prefix))
}

/// Returns true if `pkg` is one of Phone MCP's own helper packages (`io.local.vdhost`, `io.local.phonebridge`).
pub fn is_self_package(pkg: &str) -> bool {
    let p = pkg.trim();
    if p.is_empty() {
        return false;
    }
    SELF_PACKAGES.contains(&p)
}

/// Returns true if `pkg` is forbidden in notification capture rules (immutable Layer 1 deny-list
/// plus Phone MCP's own helper packages).
pub fn is_capture_denied_package(pkg: &str) -> bool {
    is_hard_denied_package(pkg) || is_self_package(pkg)
}

/// Returns true if a component / window name matches sensitive payment, biometric, password, or lockscreen sub-activities.
pub fn is_sensitive_activity(component_or_window: &str) -> bool {
    let s = component_or_window.trim();
    if s.is_empty() {
        return false;
    }
    wechat_pay_regex().is_match(s) || sensitive_activity_regex().is_match(s)
}

/// Combined Layer 1 check for package + optional activity/window component.
pub fn is_sensitive_context(pkg: &str, component_or_window: Option<&str>) -> bool {
    if is_hard_denied_package(pkg) {
        return true;
    }
    if let Some(comp) = component_or_window
        && is_sensitive_activity(comp)
    {
        return true;
    }
    false
}

fn otp_context_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)((?:验证码|校验码|动态码|安全码|口令|verification\s*code|passcode|otp|auth\s*code)\s*[:：为是]?\s*)(\d{4,8})([^0-9]|$)")
            .expect("valid otp regex")
    })
}

fn otp_reverse_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(^|[^0-9])(\d{4,8})(\s*(?:为您的|是您的|为|是)?\s*(?:验证码|校验码|动态码|安全码))",
        )
        .expect("valid reverse otp regex")
    })
}

fn cn_id_card_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(^|[^0-9])([1-9]\d{5}(?:19|20)\d{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\d|3[01])\d{3}[\dXx])([^0-9A-Za-z]|$)")
            .expect("valid cn id card regex")
    })
}

fn bank_card_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(^|[^0-9])((?:\d[ -]?){15,18}\d)([^0-9]|$)").expect("valid bank card regex")
    })
}

fn cn_mobile_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(^|[^0-9])((?:\+?86[-\s]?)?1[3-9]\d{9})([^0-9]|$)")
            .expect("valid cn mobile regex")
    })
}

fn passes_luhn(digits: &str) -> bool {
    let mut sum = 0u32;
    let mut double = false;
    for b in digits.bytes().rev() {
        if !b.is_ascii_digit() {
            return false;
        }
        let mut d = u32::from(b - b'0');
        if double {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
        double = !double;
    }
    sum.is_multiple_of(10)
}

// Keep both boundaries available for the next match. Two adjacent numbers
// may share a single punctuation character.
fn redact_numbers(
    input: &str,
    pattern: &Regex,
    replacement: &str,
    check: impl Fn(&str) -> bool,
) -> String {
    let mut out = String::new();
    let (mut start, mut copied) = (0, 0);
    while let Some(captures) = pattern.captures_at(input, start) {
        let number = captures.get(2).expect("number capture");
        if check(number.as_str()) {
            out.push_str(&input[copied..number.start()]);
            out.push_str(replacement);
            copied = number.end();
        }
        start = number.end();
    }
    out.push_str(&input[copied..]);
    out
}

/// Secondary Layer 3 redactor removing OTPs, Chinese ID cards, bank card numbers (Luhn), and Chinese mobile numbers.
pub fn redact_sensitive_text(input: &str) -> String {
    let s = otp_context_regex().replace_all(input, "${1}[REDACTED_OTP]${3}");
    let s = otp_reverse_regex().replace_all(&s, "${1}[REDACTED_OTP]${3}");
    let s = redact_numbers(&s, cn_id_card_regex(), "[REDACTED_ID]", |_| true);
    let s = redact_numbers(&s, bank_card_regex(), "[REDACTED_CARD]", |number| {
        let digits: String = number.chars().filter(|c| c.is_ascii_digit()).collect();
        (16..=19).contains(&digits.len()) && passes_luhn(&digits)
    });
    redact_numbers(&s, cn_mobile_regex(), "[REDACTED_PHONE]", |_| true)
}

/// Stable keyed HMAC-SHA384 pseudonymizer (`User_<8 hex>`), scoped by `(anon_key, conv_key, sender)`.
pub fn pseudonymize_sender(anon_key: &[u8; 32], conv_key: &str, sender: &str) -> String {
    let trimmed = sender.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let tag = hmac_sha384(
        anon_key,
        &[
            b"phone-mcp:v1:pseudonym",
            conv_key.as_bytes(),
            trimmed.as_bytes(),
        ],
    );
    format!("User_{}", &hex_encode(&tag)[..8])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hard_deny_list_and_activity_checks() {
        assert!(is_hard_denied_package("com.chinamworld.bocmbci"));
        assert!(is_hard_denied_package("com.icbc"));
        assert!(is_hard_denied_package("com.eg.android.AlipayGphone"));
        assert!(is_hard_denied_package("com.ccb.something.new"));
        assert!(is_hard_denied_package("com.topjohnwu.magisk"));
        assert!(!is_hard_denied_package("com.tencent.mm"));
        assert!(!is_hard_denied_package("com.android.launcher3"));
        assert!(!is_hard_denied_package("io.local.vdhost"));
        assert!(!is_hard_denied_package("io.local.phonebridge"));

        assert!(is_self_package("io.local.vdhost"));
        assert!(is_self_package(" io.local.phonebridge "));
        assert!(!is_self_package("com.tencent.mm"));
        assert!(!is_self_package(""));

        assert!(is_capture_denied_package("io.local.vdhost"));
        assert!(is_capture_denied_package("io.local.phonebridge"));
        assert!(is_capture_denied_package("io.local.phonecapture"));
        assert!(is_capture_denied_package("com.chinamworld.bocmbci"));
        assert!(is_capture_denied_package("com.ccb.something.new"));
        assert!(!is_capture_denied_package("com.tencent.mm"));
        assert!(!is_capture_denied_package("com.android.launcher3"));

        assert!(is_sensitive_context(
            "com.tencent.mm",
            Some("com.tencent.mm/.plugin.wallet.ui.WalletBalanceManagerUI")
        ));
        assert!(is_sensitive_context(
            "com.example.shop",
            Some("com.example.shop/.CashierPayActivity")
        ));
        assert!(!is_sensitive_context(
            "com.tencent.mm",
            Some("com.tencent.mm/.ui.LauncherUI")
        ));
    }

    #[test]
    fn redaction_and_pseudonymization() {
        let raw = "您的验证码：849201，5分钟内有效；手机13812345678，身份证11010119900101123X，卡号6222 0202 0000 0000 009";
        let out = redact_sensitive_text(raw);
        assert!(out.contains("[REDACTED_OTP]"));
        assert!(!out.contains("849201"));
        assert!(out.contains("[REDACTED_PHONE]"));
        assert!(!out.contains("13812345678"));
        assert!(out.contains("[REDACTED_ID]"));
        assert!(!out.contains("11010119900101123X"));

        let rev = redact_sensitive_text("123456 为您的动态码");
        assert!(rev.contains("[REDACTED_OTP]"));
        assert!(!rev.contains("123456"));

        let key = [0x11u8; 32];
        let a1 = pseudonymize_sender(&key, "chat-1", "张三");
        let a2 = pseudonymize_sender(&key, "chat-1", "张三");
        let b1 = pseudonymize_sender(&key, "chat-2", "张三");
        assert_eq!(a1, a2);
        assert!(a1.starts_with("User_"));
        assert_eq!(a1.len(), 13);
        assert_ne!(a1, b1);
    }
}
