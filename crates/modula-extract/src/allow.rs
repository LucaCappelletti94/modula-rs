//! Comments that accept a finding, as in `// modula: allow(over-exposed)`.

use modula_ir::Position;
use ra_ap_ide::Edition;
use ra_ap_syntax::{AstNode as _, AstToken as _, SourceFile, SyntaxNode, TextSize, ast};

const MARKER: &str = "modula: allow(";

/// Whether an item of the Rust file `source` that holds the position `at` has a
/// `// modula: allow(rule)` comment above it.
#[must_use]
pub fn allows(source: &str, at: Position, rule: &str) -> bool {
    if !source.contains(MARKER) {
        return false;
    }
    let above: usize = source
        .split_inclusive('\n')
        .take((at.line as usize).saturating_sub(1))
        .map(str::len)
        .sum();
    let offset = above + (at.column as usize).saturating_sub(1);
    let file = SourceFile::parse(source, Edition::LATEST).tree();
    let Some(offset) = TextSize::try_from(offset)
        .ok()
        .filter(|&offset| file.syntax().text_range().contains(offset))
    else {
        return false;
    };
    file.syntax()
        .token_at_offset(offset)
        .right_biased()
        .into_iter()
        .flat_map(|token| token.parent_ancestors())
        .filter(takes_comments)
        .flat_map(|node| node.children_with_tokens())
        .filter_map(|child| ast::Comment::cast(child.into_token()?))
        .any(|comment| allowed_rules(comment.text()).any(|allowed| allowed == rule))
}

/// Whether the parser makes the comments above `node` part of it.
fn takes_comments(node: &SyntaxNode) -> bool {
    ast::Item::can_cast(node.kind())
        || ast::Variant::can_cast(node.kind())
        || ast::RecordField::can_cast(node.kind())
}

/// The rules a comment allows. A doc comment allows none.
fn allowed_rules(comment: &str) -> impl Iterator<Item = &str> {
    comment
        .strip_prefix("//")
        .and_then(|text| text.trim_start().strip_prefix(MARKER))
        .and_then(|text| text.split_once(')'))
        .into_iter()
        .flat_map(|(rules, _)| rules.split(','))
        .map(str::trim)
}

#[cfg(test)]
mod tests {
    use super::allows;
    use modula_ir::Position;

    /// Whether `source` allows `rule` where `needle` is first written.
    fn allowed(source: &str, needle: &str, rule: &str) -> bool {
        let offset = source.find(needle).expect("needle");
        let before = &source[..offset];
        let line = before.matches('\n').count() + 1;
        let column = offset - before.rfind('\n').map_or(0, |at| at + 1) + 1;
        let at = Position {
            line: line.try_into().expect("small"),
            column: column.try_into().expect("small"),
        };
        allows(source, at, rule)
    }

    #[test]
    fn a_comment_covers_the_item_below_it_only() {
        let source = "fn a() {}\n// modula: allow(new-cycle)\nfn b() { c() }\nfn d() {}\n";
        assert!(allowed(source, "c()", "new-cycle"));
        assert!(!allowed(source, "c()", "over-exposed"));
        assert!(!allowed(source, "a()", "new-cycle"));
        assert!(!allowed(source, "d()", "new-cycle"));
    }

    #[test]
    fn docs_and_attributes_may_follow_the_comment() {
        let source = "// modula: allow(over-exposed)\n/// Docs.\n#[inline]\npub fn a() {}\n";
        assert!(allowed(source, "pub", "over-exposed"));
        let source = "/// Docs.\n#[inline]\n// modula: allow(over-exposed)\npub fn a() {}\n";
        assert!(allowed(source, "pub", "over-exposed"));
    }

    #[test]
    fn a_comment_may_name_several_rules_and_a_reason() {
        let source =
            "// modula: allow(new-cycle, over-exposed) the parser needs it\npub fn a() {}\n";
        assert!(allowed(source, "pub", "new-cycle"));
        assert!(allowed(source, "pub", "over-exposed"));
    }

    #[test]
    fn a_comment_on_an_impl_covers_its_methods() {
        let source = "struct S;\n// modula: allow(over-exposed)\nimpl S {\n    pub fn a() {}\n}\n";
        assert!(allowed(source, "pub", "over-exposed"));
    }

    #[test]
    fn a_comment_covers_an_import_a_variant_and_a_field() {
        let source = "// modula: allow(new-cycle)\nuse crate::b;\n";
        assert!(allowed(source, "b;", "new-cycle"));
        let source =
            "enum E {\n    // modula: allow(new-cycle)\n    A(crate::B),\n    C(crate::D),\n}\n";
        assert!(allowed(source, "B", "new-cycle"));
        assert!(!allowed(source, "D", "new-cycle"));
        let source = "struct S {\n    // modula: allow(new-cycle)\n    a: crate::B,\n}\n";
        assert!(allowed(source, "B", "new-cycle"));
    }

    #[test]
    fn a_comment_that_belongs_to_no_item_allows_nothing() {
        for source in [
            "// modula: allow(over-exposed)\n\npub fn a() {}\n",
            "/// modula: allow(over-exposed)\npub fn a() {}\n",
            "//! modula: allow(over-exposed)\npub fn a() {}\n",
            "// modula: allow(over-exposed\npub fn a() {}\n",
            "pub fn a() {\n    // modula: allow(over-exposed)\n}\n",
        ] {
            assert!(!allowed(source, "pub", "over-exposed"), "{source}");
        }
    }

    #[test]
    fn a_position_past_the_end_is_not_allowed() {
        let at = Position { line: 9, column: 9 };
        let source = "// modula: allow(over-exposed)\npub fn a() {}\n";
        assert!(!allows(source, at, "over-exposed"));
    }
}
