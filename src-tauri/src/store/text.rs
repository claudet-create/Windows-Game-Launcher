//! Store descriptions arrive as HTML; the game page shows plain text.

/// Plain text from a store's HTML description: tags removed, `<br>`/`</p>`/`</li>` as line breaks,
/// common entities decoded, at most one blank line between paragraphs, trimmed.
pub fn html_to_text(html: &str) -> String {
    // Tags → nothing, or a line break / paragraph break for block-level ones.
    let mut raw = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        raw.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            rest = &rest[start..];
            break;
        };
        let tag = rest[start + 1..start + end].trim().to_ascii_lowercase();
        let name: String = tag.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        match name.as_str() {
            "br" | "li" if !tag.starts_with('/') => raw.push('\n'),
            "p" | "div" | "ul" | "ol" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => raw.push_str("\n\n"),
            _ => {}
        }
        rest = &rest[start + end + 1..];
    }
    raw.push_str(rest);

    let decoded = raw
        .replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&rsquo;", "\u{2019}")
        .replace("&lsquo;", "\u{2018}")
        .replace("&rdquo;", "\u{201D}")
        .replace("&ldquo;", "\u{201C}")
        .replace("&mdash;", "\u{2014}")
        .replace("&ndash;", "\u{2013}")
        .replace("&hellip;", "\u{2026}")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");

    // Squash spaces within lines, then keep at most one blank line between paragraphs.
    let mut out = String::new();
    let mut blank = 0;
    for line in decoded.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")) {
        if line.is_empty() {
            blank += 1;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank > 0 { "\n\n" } else { "\n" });
        }
        out.push_str(&line);
        blank = 0;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::html_to_text;

    #[test]
    fn strips_tags_and_keeps_paragraphs() {
        let html = "<p>Run, <b>hide</b>.</p><p>Survive.<br>Or don't.</p>";
        assert_eq!(html_to_text(html), "Run, hide.\n\nSurvive.\nOr don't.");
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(html_to_text("Tom &amp; Jerry &quot;live&quot; &lt;3 it&#39;s&nbsp;fine"), "Tom & Jerry \"live\" <3 it's fine");
    }

    #[test]
    fn collapses_blank_lines_and_spaces() {
        assert_eq!(html_to_text("  <div>One</div>\n\n\n<div>   Two   words</div>  "), "One\n\nTwo words");
    }

    #[test]
    fn list_items_become_lines() {
        assert_eq!(html_to_text("<ul><li>Fast</li><li>Fun</li></ul>"), "Fast\nFun");
    }

    #[test]
    fn plain_text_passes_through() {
        assert_eq!(html_to_text("Just words."), "Just words.");
    }
}
