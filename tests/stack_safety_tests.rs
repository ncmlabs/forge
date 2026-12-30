// #821: deep expressions and recursion must fail cleanly, never abort the process.

use forge::parser::{self, MAX_NESTING_DEPTH};

#[test]
fn nested_parentheses_beyond_the_limit_are_a_parse_diagnostic() {
    let depth = MAX_NESTING_DEPTH + 1;
    let source = format!(
        "fn main\n  x = {}1{}\n  say x\n",
        "(".repeat(depth),
        ")".repeat(depth)
    );
    let err = parser::parse(&source).expect_err("nesting past the limit must fail");
    let diag = err.to_diagnostic("nested.forge");
    assert_eq!(diag.code, "E001");
    assert!(
        diag.message.contains("maximum depth"),
        "diagnostic: {}",
        diag.message
    );
    assert!(diag.span.start > 0, "diagnostic must carry a location");
}

#[test]
fn nesting_at_the_limit_still_parses() {
    let depth = MAX_NESTING_DEPTH;
    let source = format!(
        "fn main\n  x = {}1{}\n  say x\n",
        "(".repeat(depth),
        ")".repeat(depth)
    );
    parser::parse(&source).expect("nesting at the limit must parse");
}

#[test]
fn nested_calls_and_arrays_beyond_the_limit_are_diagnostics() {
    let depth = MAX_NESTING_DEPTH + 1;
    let calls = format!(
        "fn main\n  x = {}1{}\n  say x\n",
        "f(".repeat(depth),
        ")".repeat(depth)
    );
    let err = parser::parse(&calls).expect_err("nested calls past the limit must fail");
    assert_eq!(err.to_diagnostic("calls.forge").code, "E001");

    let arrays = format!(
        "fn main\n  x = {}1{}\n  say x\n",
        "[".repeat(depth),
        "]".repeat(depth)
    );
    let err = parser::parse(&arrays).expect_err("nested arrays past the limit must fail");
    assert_eq!(err.to_diagnostic("arrays.forge").code, "E001");
}
