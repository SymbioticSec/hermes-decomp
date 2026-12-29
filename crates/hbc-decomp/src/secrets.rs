// Scan the HBC string table for likely secrets / credentials.

use crate::file::BytecodeFile;
use regex::Regex;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct SecretHit {
    pub string_id: u32,
    pub category: String,
    pub pattern_name: String,
    pub value: String,
    /// Value with middle redacted for safe display.
    pub redacted: String,
}

struct Pattern {
    category: &'static str,
    name: &'static str,
    re: Regex,
}

fn patterns() -> &'static [Pattern] {
    static PATS: OnceLock<Vec<Pattern>> = OnceLock::new();
    PATS.get_or_init(|| {
        let mk = |category, name, pat| Pattern {
            category,
            name,
            re: Regex::new(pat).expect("secret regex"),
        };
        vec![
            mk("aws", "aws_access_key_id", r"\bAKIA[0-9A-Z]{16}\b"),
            mk("aws", "aws_temp_access_key_id", r"\bASIA[0-9A-Z]{16}\b"),
            mk(
                "aws",
                "aws_secret_access_key",
                r#"(?i)aws.{0,20}secret.{0,20}[:=]\s*['"]?[0-9a-zA-Z/+]{40}['"]?"#,
            ),
            mk("google", "gcp_api_key", r"\bAIza[0-9A-Za-z\-_]{35}\b"),
            mk("stripe", "stripe_live_key", r"\bsk_live_[0-9a-zA-Z]{20,}\b"),
            mk("stripe", "stripe_test_key", r"\bsk_test_[0-9a-zA-Z]{20,}\b"),
            mk("openai", "openai_api_key", r"\bsk-(?:proj-)?[A-Za-z0-9_-]{20,}\b"),
            mk("anthropic", "anthropic_api_key", r"\bsk-ant-[A-Za-z0-9_-]{20,}\b"),
            mk("github", "github_pat", r"\bghp_[0-9A-Za-z]{36}\b"),
            mk("github", "github_fine_grained_pat", r"\bgithub_pat_[0-9A-Za-z_]{22,}\b"),
            mk("github", "github_oauth", r"\bgho_[0-9A-Za-z]{36}\b"),
            mk("github", "github_app_token", r"\bgh[su]_[0-9A-Za-z]{36}\b"),
            mk("slack", "slack_token", r"\bxox[baprs]-[0-9A-Za-z-]{10,}\b"),
            mk(
                "slack",
                "slack_webhook",
                r"https://hooks\.slack\.com/services/T[A-Z0-9]+/B[A-Z0-9]+/[A-Za-z0-9]+",
            ),
            mk(
                "sendgrid",
                "sendgrid_api_key",
                r"\bSG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}\b",
            ),
            mk("twilio", "twilio_key", r"\b(?:AC|SK)[0-9a-f]{32}\b"),
            mk(
                "jwt",
                "jwt",
                r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
            ),
            mk(
                "private_key",
                "pem_private_key",
                r"-----BEGIN (?:RSA |EC |OPENSSH |DSA )?PRIVATE KEY-----",
            ),
            mk(
                "database",
                "db_connection_url",
                r#"(?i)(?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|redis|rediss|amqp)://[^:\s/@]+:[^@\s/]+@[^\s"']+"#,
            ),
            mk(
                "url",
                "internal_url",
                r#"https?://(?:localhost|127\.0\.0\.1|10\.\d+\.\d+\.\d+|172\.(?:1[6-9]|2\d|3[01])\.\d+\.\d+|192\.168\.\d+\.\d+)(?::\d+)?[^\s"']*"#,
            ),
            mk(
                "url",
                "api_url",
                r#"https?://[a-zA-Z0-9._-]*api[a-zA-Z0-9._-]*/[^\s"']{0,80}"#,
            ),
            mk(
                "generic",
                "bearer_token",
                r"(?i)\bbearer\s+[A-Za-z0-9\-._~+/]{16,}=*(?:\s|$)",
            ),
            mk(
                "generic",
                "password_assign",
                r#"(?i)\b(?:password|passwd|pwd)\s*[:=]\s*['"]?[^\s'"]{6,}['"]?"#,
            ),
            mk(
                "generic",
                "api_key_assign",
                r#"(?i)\b(?:api[_-]?key|apikey|secret[_-]?key)\s*[:=]\s*['"]?[^\s'"]{8,}['"]?"#,
            ),
        ]
    })
}

fn redact(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 8 {
        return "*".repeat(chars.len());
    }
    let head: String = chars.iter().take(4).collect();
    let tail: String = chars
        .iter()
        .rev()
        .take(4)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{head}…{tail}")
}

// Scan all strings with built-in patterns plus optional custom (name, regex).
pub fn scan_secrets(file: &BytecodeFile, extra: &[(String, Regex)]) -> Vec<SecretHit> {
    let mut hits = Vec::new();
    for (id, entry) in file.strings.iter().enumerate() {
        let val = &entry.value;
        if val.len() < 6 {
            continue;
        }
        for p in patterns() {
            if p.re.is_match(val) {
                hits.push(SecretHit {
                    string_id: id as u32,
                    category: p.category.to_string(),
                    pattern_name: p.name.to_string(),
                    value: val.clone(),
                    redacted: redact(val),
                });
            }
        }
        for (name, re) in extra {
            if re.is_match(val) {
                hits.push(SecretHit {
                    string_id: id as u32,
                    category: "custom".into(),
                    pattern_name: name.clone(),
                    value: val.clone(),
                    redacted: redact(val),
                });
            }
        }
    }
    hits
}

pub fn scan_secrets_with_custom(
    file: &BytecodeFile,
    custom: &[(String, String)],
) -> std::result::Result<Vec<SecretHit>, regex::Error> {
    let mut compiled = Vec::new();
    for (name, pat) in custom {
        compiled.push((name.clone(), Regex::new(pat)?));
    }
    Ok(scan_secrets(file, &compiled))
}

pub fn format_secrets_report(hits: &[SecretHit], redact_values: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!("# Secret scan: {} hit(s)\n", hits.len()));
    for h in hits {
        let val = if redact_values {
            h.redacted.as_str()
        } else {
            h.value.as_str()
        };
        out.push_str(&format!(
            "[{}] {} string#{}: {}\n",
            h.category, h.pattern_name, h.string_id, val
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::StringTableEntry;
    use crate::format::{BytecodeHeader, FunctionHeaderLayout, HeaderLayout};

    fn dummy_file(strings: &[&str]) -> BytecodeFile {
        BytecodeFile {
            header: BytecodeHeader {
                magic: 0,
                version: 96,
                source_hash: [0; 20],
                file_length: 0,
                global_code_index: 0,
                function_count: 0,
                string_kind_count: 0,
                identifier_count: 0,
                string_count: strings.len() as u32,
                overflow_string_count: 0,
                string_storage_size: 0,
                big_int_count: None,
                big_int_storage_size: None,
                reg_exp_count: 0,
                reg_exp_storage_size: 0,
                literal_value_buffer_size: None,
                array_buffer_size: None,
                obj_key_buffer_size: 0,
                obj_value_buffer_size: None,
                obj_shape_table_count: None,
                num_string_switch_imms: None,
                segment_id: None,
                cjs_module_offset: None,
                cjs_module_count: 0,
                function_source_count: None,
                debug_info_offset: 0,
                options: 0,
                layout: HeaderLayout::Legacy,
                function_header_layout: FunctionHeaderLayout::Legacy16,
            },
            function_headers: vec![],
            string_kinds: vec![],
            identifier_hashes: vec![],
            strings: strings
                .iter()
                .map(|s| StringTableEntry {
                    value: (*s).into(),
                    is_utf16: false,
                    is_identifier: false,
                })
                .collect(),
            big_int_table: vec![],
            big_int_storage: vec![],
            reg_exp_table: vec![],
            reg_exp_storage: vec![],
            array_buffer: vec![],
            literal_value_buffer: vec![],
            obj_key_buffer: vec![],
            obj_value_buffer: vec![],
            obj_shape_table: vec![],
            cjs_module_table: vec![],
            function_source_table: vec![],
            instruction_offset: 0,
            instructions: vec![],
            debug_info: None,
            exception_handlers: Default::default(),
            sections: vec![],
            raw_bytes: None,
        }
    }

    #[test]
    fn detects_aws_key() {
        // Assemble a value matching the AWS access key shape (AKIA + 16 chars) at
        // runtime so no literal credential is stored in the source.
        let aws = format!("AKIA{}", "1234567890ABCDEF");
        let f = dummy_file(&[aws.as_str(), "hello"]);
        let hits = scan_secrets(&f, &[]);
        assert!(hits.iter().any(|h| h.pattern_name == "aws_access_key_id"));
    }

    #[test]
    fn detects_jwt() {
        let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
        let f = dummy_file(&[jwt]);
        let hits = scan_secrets(&f, &[]);
        assert!(hits.iter().any(|h| h.pattern_name == "jwt"));
    }

    #[test]
    fn detects_modern_secrets_and_avoids_bearer_false_positive() {
        let db = "postgres://admin:SuperSecretPass123@db.prod.local:5432/app";
        let oai = format!("sk-proj-{}", "AbCdEf0123456789GhIjKlMnOp");
        let ant = format!("sk-ant-{}", "AbCdEf0123456789GhIjKlMnOp");
        let gh = format!("github_pat_{}", "1234567890abcdefghijklmno");
        let pw = "password=mySecretValue99";
        let benign = "Bearer token is missing";
        let f = dummy_file(&[db, &oai, &ant, &gh, pw, benign]);
        let hits = scan_secrets(&f, &[]);
        assert!(hits.iter().any(|h| h.pattern_name == "db_connection_url"));
        assert!(hits.iter().any(|h| h.pattern_name == "openai_api_key"));
        assert!(hits.iter().any(|h| h.pattern_name == "anthropic_api_key"));
        assert!(hits
            .iter()
            .any(|h| h.pattern_name == "github_fine_grained_pat"));
        assert!(hits.iter().any(|h| h.pattern_name == "password_assign"));
        assert!(!hits.iter().any(|h| h.value == benign));
    }
}
