//! Standards-compliant JUnit XML report generator (GitHub Actions / GitLab CI / Jenkins).

use ordovm_proto::{TestCaseOutcome, TestStatus};
use std::fs;
use std::path::Path;

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// Render a slice of `TestCaseOutcome`s into a valid JUnit XML document.
pub fn render_junit_xml(suite_name: &str, total_ms: u64, cases: &[TestCaseOutcome]) -> String {
    let total = cases.len();
    let failures = cases
        .iter()
        .filter(|c| matches!(c.status, TestStatus::Failed | TestStatus::Crashed | TestStatus::TimedOut))
        .count();
    let skipped = cases
        .iter()
        .filter(|c| c.status == TestStatus::Skipped)
        .count();
    let time_s = (total_ms as f64) / 1000.0;

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str(&format!(
        "<testsuites name=\"{}\" tests=\"{total}\" failures=\"{failures}\" skipped=\"{skipped}\" time=\"{time_s:.3}\">\n",
        xml_escape(suite_name)
    ));
    xml.push_str(&format!(
        "  <testsuite name=\"{}\" tests=\"{total}\" failures=\"{failures}\" skipped=\"{skipped}\" time=\"{time_s:.3}\">\n",
        xml_escape(suite_name)
    ));

    for case in cases {
        let t_s = (case.duration_ms as f64) / 1000.0;
        xml.push_str(&format!(
            "    <testcase classname=\"{}\" name=\"{}\" time=\"{t_s:.3}\"",
            xml_escape(&case.classname),
            xml_escape(&case.name)
        ));
        let has_children = case.status != TestStatus::Passed || !case.stdout.is_empty();
        if !has_children {
            xml.push_str("/>\n");
            continue;
        }
        xml.push_str(">\n");
        match case.status {
            TestStatus::Passed => {}
            TestStatus::Skipped => {
                xml.push_str("      <skipped/>\n");
            }
            TestStatus::Failed | TestStatus::Crashed | TestStatus::TimedOut => {
                let kind = match case.status {
                    TestStatus::Crashed => "Crash",
                    TestStatus::TimedOut => "Timeout",
                    _ => "AssertionError",
                };
                let msg = case
                    .failure_message
                    .as_deref()
                    .unwrap_or("test failed");
                xml.push_str(&format!(
                    "      <failure type=\"{kind}\" message=\"{}\">{}</failure>\n",
                    xml_escape(msg),
                    xml_escape(msg)
                ));
            }
        }
        if !case.stdout.is_empty() {
            xml.push_str(&format!(
                "      <system-out>{}</system-out>\n",
                xml_escape(&case.stdout)
            ));
        }
        xml.push_str("    </testcase>\n");
    }

    xml.push_str("  </testsuite>\n");
    xml.push_str("</testsuites>\n");
    xml
}

pub fn write_junit_xml(
    path: &Path,
    suite_name: &str,
    total_ms: u64,
    cases: &[TestCaseOutcome],
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path, render_junit_xml(suite_name, total_ms, cases))
}
