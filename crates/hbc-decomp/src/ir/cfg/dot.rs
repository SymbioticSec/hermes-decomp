use super::CFG;
use crate::ir::Terminator;

// Escape text for a double-quoted DOT string. A `"` would end the string and a
// raw line break or a stray backslash changes what Graphviz reads.
fn escape_dot(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

pub fn generate_dot(cfg: &CFG, function_name: &str) -> String {
    let mut out = String::new();
    out.push_str("digraph CFG {\n");
    out.push_str("  node [shape=box, fontname=\"Courier\", style=filled, fillcolor=white];\n");
    out.push_str(&format!("  label=\"{}\";\n", escape_dot(function_name)));
    out.push_str("  labelloc=\"t\";\n");

    for (id, block) in cfg.blocks_with_ids() {
        let mut label = String::new();
        label.push_str(&format!("B{}\\l", id.0));
        label.push_str("----------------\\l");

        for stmt in &block.statements {
            let s = escape_dot(&stmt.to_string());
            label.push_str(&format!("{s}\\l"));
        }

        let term_str = escape_dot(&block.terminator.to_string());
        label.push_str(&format!("{term_str}\\l"));

        out.push_str(&format!("  {} [label=\"{}\"];\n", id.0, label));
    }

    for (id, block) in cfg.blocks_with_ids() {
        match &block.terminator {
            Terminator::Jump(target) => {
                out.push_str(&format!("  {} -> {};\n", id.0, target.0));
            }
            Terminator::Branch {
                true_target,
                false_target,
                ..
            } => {
                out.push_str(&format!(
                    "  {} -> {} [label=\"true\", color=green];\n",
                    id.0, true_target.0
                ));
                out.push_str(&format!(
                    "  {} -> {} [label=\"false\", color=red];\n",
                    id.0, false_target.0
                ));
            }
            Terminator::Switch { cases, default, .. } => {
                for (val, target) in cases {
                    out.push_str(&format!(
                        "  {} -> {} [label=\"{}\"];\n",
                        id.0,
                        target.0,
                        escape_dot(&val.to_string())
                    ));
                }
                out.push_str(&format!(
                    "  {} -> {} [label=\"default\"];\n",
                    id.0, default.0
                ));
            }
            Terminator::Return(_) | Terminator::Throw(_) => {}
            Terminator::None => {}
        }
    }

    out.push_str("}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Constant, Expression, Statement};

    fn string(s: &str) -> Expression {
        Expression::constant(Constant::String(s.into()))
    }

    // Every quoted string of the DOT text is closed on its own line: skipping
    // escaped characters, each line holds an even number of quotes.
    fn assert_balanced(dot: &str) {
        for line in dot.lines() {
            let mut quotes = 0;
            let mut chars = line.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => {
                        chars.next();
                    }
                    '"' => quotes += 1,
                    _ => {}
                }
            }
            assert_eq!(quotes % 2, 0, "unbalanced quotes: {line}");
        }
    }

    #[test]
    fn escapes_every_special_character() {
        assert_eq!(escape_dot("a\"b\\c\nd\re"), "a\\\"b\\\\c\\nd\\re");
        assert_eq!(escape_dot("plain"), "plain");
    }

    #[test]
    fn labels_with_quotes_stay_inside_their_string() {
        let mut cfg = CFG::new();
        let target = cfg.create_block();
        let entry = cfg.entry_block_mut();
        entry.push(Statement::Expr(string("say \"hi\"\\\n")));
        entry.set_terminator(Terminator::Switch {
            value: string("x\"y"),
            cases: vec![(string("alpha"), target)],
            default: target,
        });
        let dot = generate_dot(&cfg, "get \"name\"");
        assert_balanced(&dot);
        assert!(dot.contains("label=\"get \\\"name\\\"\""), "{dot}");
        assert!(dot.contains("[label=\"\\\"alpha\\\"\"]"), "{dot}");
    }
}
