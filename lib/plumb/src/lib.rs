//! Plan 9 `plumb(6)` message codec, regex plumbing rules engine, and client API
//! (`#![forbid(unsafe_code)]`).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod msg;
pub mod rules;

pub use msg::{PlumbMsg, format_attrs, open_port, parse_attrs, recv, send};
pub use rules::{Action, FsProbe, Pattern, Route, RuleSet, Rules};

#[cfg(test)]
mod tests {
    use alloc::string::String;

    use super::*;

    struct MockFs;
    impl FsProbe for MockFs {
        fn is_file(&self, path: &str) -> bool {
            path == "/tmp/hello.txt" || path == "/src/main.rs"
        }
        fn is_dir(&self, path: &str) -> bool {
            path == "/tmp" || path == "/src"
        }
    }

    #[test]
    fn pack_and_unpack_roundtrip() {
        let mut msg = PlumbMsg::text("rio", "edit", "/usr/eve", "/tmp/hello.txt");
        msg.set_attr("addr", "42");
        msg.set_attr("note", "has spaces & 'quote'");
        let bytes = msg.pack();
        let (decoded, consumed) = PlumbMsg::unpack(&bytes).expect("unpack");
        assert_eq!(consumed, bytes.len());
        assert_eq!(decoded, msg);
    }

    #[test]
    fn rules_route_file_with_line_address_to_edit() {
        let rules_text = r"
addr=([0-9]+|/[a-zA-Z0-9_]+/)

type is text
data matches ([a-zA-Z0-9_./\-]+):($addr)
arg isfile $1
data set $file
attr add addr=$2
plumb to edit

type is text
data matches ([a-zA-Z0-9_./\-]+)
arg isfile $1
data set $file
plumb to edit
";
        let rules = Rules::parse(rules_text, |_| None);
        let msg = PlumbMsg::text("rc", "", "/tmp", "hello.txt:42");
        let route = rules.evaluate(&msg, &MockFs).expect("should match");
        match route {
            Route::Port { port, msg } => {
                assert_eq!(port, "edit");
                assert_eq!(msg.data_str(), "/tmp/hello.txt");
                assert_eq!(msg.attr("addr"), Some("42"));
            }
            Route::Start { .. } => panic!("expected edit port"),
        }
    }

    #[test]
    fn include_directive_expands_subrules() {
        let top = "include fileaddr\n";
        let inc = "type is text\ndata matches ([a-z/]+)\narg isdir $1\ndata set $dir\nplumb to edit\n";
        let rules = Rules::parse(top, |name| (name == "fileaddr").then(|| String::from(inc)));
        let msg = PlumbMsg::text("acme", "", "/", "/src");
        let Some(Route::Port { port, msg }) = rules.evaluate(&msg, &MockFs) else {
            panic!("expected port");
        };
        assert_eq!(port, "edit");
        assert_eq!(msg.data_str(), "/src");
    }
}
