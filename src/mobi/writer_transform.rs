//! High-performance HTML/CSS transformation for MOBI writing.
//!
//! Uses single-pass processing and avoids allocations where possible.

use bstr::ByteSlice;
use memchr::memmem;
use std::collections::HashMap;

/// Fixed-size base32 encoding (no allocation)
/// Writes 4 digits to the provided slice, returns the slice
#[inline]
pub fn write_base32_4(num: usize, buf: &mut [u8; 4]) {
    const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";
    buf[3] = DIGITS[num % 32];
    buf[2] = DIGITS[(num / 32) % 32];
    buf[1] = DIGITS[(num / 1024) % 32];
    buf[0] = DIGITS[(num / 32768) % 32];
}

/// Fixed-size base32 encoding for 10 digits (link offsets)
#[inline]
pub fn write_base32_10(num: usize, buf: &mut [u8; 10]) {
    const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";
    let mut n = num;
    for i in (0..10).rev() {
        buf[i] = DIGITS[n % 32];
        n /= 32;
    }
}

/// Information about a collected link for later resolution
pub struct CollectedLink {
    pub target_file: String,
    pub fragment: String,
}

/// Result of HTML rewriting
pub struct RewriteResult {
    pub html: Vec<u8>,
    pub links: Vec<CollectedLink>,
}

/// Single-pass HTML rewriting for kindle: references.
///
/// Rewrites:
/// - `<link href="...css">` → `kindle:flow:XXXX?mime=text/css`
/// - `<img src="...">` → `kindle:embed:XXXX?mime=...`
/// - `<a href="...">` (internal) → placeholder for later resolution
pub fn rewrite_html_references_fast(
    html: &[u8],
    html_href: &str,
    css_flow_map: &HashMap<String, usize>,
    resource_map: &HashMap<String, usize>,
    spine_hrefs: &std::collections::HashSet<&str>,
    book_resources: &HashMap<String, crate::model::Resource>,
    link_counter_start: usize,
) -> RewriteResult {
    let html = &relocate_inline_footnotes(html);
    let html = &writer_svg::rewrite_image_references(html, html_href, resource_map, book_resources);
    let mut output = Vec::with_capacity(html.len() + html.len() / 10); // ~10% overhead
    let mut links = Vec::new();
    let mut link_counter = link_counter_start;
    let mut pos = 0;

    // Pre-compute base directory (hrefs are archive entry names with
    // forward-slash separators)
    let base_dir = html_href
        .rsplit_once('/')
        .map(|(dir, _)| dir.to_string())
        .unwrap_or_default();

    // Finders for tag detection, with memoized next-match positions. A
    // cached hit stays valid while it lies at or ahead of `pos`, so
    // consuming an `<a>` tag doesn't force the `<img>`/`<link>` finders to
    // re-scan the rest of the document (previously O(tags × document) on
    // anchor-heavy chapters with no images).
    let link_finder = memmem::Finder::new(b"<link ");
    let img_finder = memmem::Finder::new(b"<img ");
    let a_finder = memmem::Finder::new(b"<a ");
    let mut next_link = link_finder.find(html);
    let mut next_img = img_finder.find(html);
    let mut next_a = a_finder.find(html);

    while pos < html.len() {
        // Refresh only the finders whose cached match has been passed.
        // A `None` stays `None`: `pos` only advances.
        if next_link.is_some_and(|p| p < pos) {
            next_link = link_finder.find(&html[pos..]).map(|p| p + pos);
        }
        if next_img.is_some_and(|p| p < pos) {
            next_img = img_finder.find(&html[pos..]).map(|p| p + pos);
        }
        if next_a.is_some_and(|p| p < pos) {
            next_a = a_finder.find(&html[pos..]).map(|p| p + pos);
        }

        // Find the earliest match
        let next_match = [next_link, next_img, next_a].into_iter().flatten().min();

        if let Some(tag_start) = next_match {
            // Copy content before this tag
            output.extend_from_slice(&html[pos..tag_start]);

            // Find tag end
            if let Some(tag_end_rel) = memchr::memchr(b'>', &html[tag_start..]) {
                let tag_end = tag_start + tag_end_rel + 1;
                let tag = &html[tag_start..tag_end];

                // Determine tag type and process
                if tag.starts_with(b"<link ") {
                    process_link_tag(tag, &base_dir, css_flow_map, &mut output);
                } else if tag.starts_with(b"<img ") {
                    process_img_tag(tag, &base_dir, resource_map, book_resources, &mut output);
                } else if tag.starts_with(b"<a ") {
                    process_anchor_tag(
                        tag,
                        html_href,
                        &base_dir,
                        spine_hrefs,
                        &mut output,
                        &mut links,
                        &mut link_counter,
                    );
                } else {
                    output.extend_from_slice(tag);
                }

                pos = tag_end;
            } else {
                // No closing >, copy rest
                output.extend_from_slice(&html[pos..]);
                break;
            }
        } else {
            // No more tags of interest
            output.extend_from_slice(&html[pos..]);
            break;
        }
    }

    RewriteResult {
        html: output,
        links,
    }
}

#[path = "writer_css.rs"]
mod writer_css;
#[path = "writer_svg.rs"]
mod writer_svg;

/// Process <link> tag, rewriting CSS href to kindle:flow
fn process_link_tag(
    tag: &[u8],
    base_dir: &str,
    css_flow_map: &HashMap<String, usize>,
    output: &mut Vec<u8>,
) {
    // Find href attribute
    if let Some(href_value) = extract_attribute_value(tag, b"href") {
        let href_str = String::from_utf8_lossy(href_value);
        let resolved = resolve_href(base_dir, &href_str);

        if let Some(&flow_idx) = css_flow_map.get(&resolved) {
            // Build new tag with kindle:flow reference
            let mut base32_buf = [0u8; 4];
            write_base32_4(flow_idx, &mut base32_buf);

            // Write tag with replaced href
            output.extend_from_slice(b"<link ");
            let mut wrote_href = false;

            // Copy attributes, replacing href
            for (name, value) in AttributeIter::new(tag) {
                if name == b"href" {
                    output.extend_from_slice(b"href=\"kindle:flow:");
                    output.extend_from_slice(&base32_buf);
                    output.extend_from_slice(b"?mime=text/css\" ");
                    wrote_href = true;
                } else {
                    output.extend_from_slice(name);
                    output.extend_from_slice(b"=\"");
                    output.extend_from_slice(value);
                    output.extend_from_slice(b"\" ");
                }
            }

            if !wrote_href {
                output.extend_from_slice(b"href=\"kindle:flow:");
                output.extend_from_slice(&base32_buf);
                output.extend_from_slice(b"?mime=text/css\" ");
            }

            // Close tag
            if tag.ends_with(b"/>") {
                output.extend_from_slice(b"/>");
            } else {
                output.push(b'>');
            }
            return;
        }
    }

    // No matching CSS flow. Don't pass the original `<link href="...css">`
    // through — its href would be a relative path Kindle can't resolve,
    // and stale stylesheet references can stall the layout engine waiting
    // for the resource. Calibre's pipeline never emits unresolved `<link>`
    // tags into the rawml. Drop it.
    let _ = tag;
}

/// Process <img> tag, rewriting src to kindle:embed
fn process_img_tag(
    tag: &[u8],
    base_dir: &str,
    resource_map: &HashMap<String, usize>,
    book_resources: &HashMap<String, crate::model::Resource>,
    output: &mut Vec<u8>,
) {
    if let Some(src_value) = extract_attribute_value(tag, b"src") {
        let src_str = String::from_utf8_lossy(src_value);
        let resolved = resolve_href(base_dir, &src_str);

        if let Some(&res_idx) = resource_map.get(&resolved) {
            let mime = book_resources
                .get(&resolved)
                .map(|r| r.media_type)
                .unwrap_or("image/jpeg");

            let mut base32_buf = [0u8; 4];
            write_base32_4(res_idx, &mut base32_buf);

            // Build new tag
            output.extend_from_slice(b"<img ");

            for (name, value) in AttributeIter::new(tag) {
                if name == b"src" {
                    output.extend_from_slice(b"src=\"kindle:embed:");
                    output.extend_from_slice(&base32_buf);
                    output.extend_from_slice(b"?mime=");
                    output.extend_from_slice(mime.as_bytes());
                    output.extend_from_slice(b"\" ");
                } else {
                    output.extend_from_slice(name);
                    output.extend_from_slice(b"=\"");
                    output.extend_from_slice(value);
                    output.extend_from_slice(b"\" ");
                }
            }

            if tag.ends_with(b"/>") {
                output.extend_from_slice(b"/>");
            } else {
                output.push(b'>');
            }
            return;
        }
    }

    output.extend_from_slice(tag);
}

/// Process <a> tag, creating placeholder for internal links
fn process_anchor_tag(
    tag: &[u8],
    html_href: &str,
    base_dir: &str,
    spine_hrefs: &std::collections::HashSet<&str>,
    output: &mut Vec<u8>,
    links: &mut Vec<CollectedLink>,
    link_counter: &mut usize,
) {
    if let Some(href_value) = extract_attribute_value(tag, b"href") {
        let href_str = String::from_utf8_lossy(href_value);

        // Skip external links
        if href_str.starts_with("http")
            || href_str.starts_with("mailto:")
            || href_str.starts_with("kindle:")
        {
            output.extend_from_slice(tag);
            return;
        }

        // Parse target file and fragment
        let (target_file, fragment) = if let Some(hash_pos) = href_str.find('#') {
            let file_part = &href_str[..hash_pos];
            let frag_part = &href_str[hash_pos + 1..];
            if file_part.is_empty() {
                (html_href.to_string(), frag_part.to_string())
            } else {
                (resolve_href(base_dir, file_part), frag_part.to_string())
            }
        } else {
            (resolve_href(base_dir, &href_str), String::new())
        };

        // Check if internal link
        if spine_hrefs.contains(target_file.as_str()) {
            *link_counter += 1;

            // Create placeholder
            let mut base32_buf = [0u8; 10];
            write_base32_10(*link_counter, &mut base32_buf);

            // Build new tag
            output.extend_from_slice(b"<a ");

            for (name, value) in AttributeIter::new(tag) {
                if name == b"href" {
                    output.extend_from_slice(b"href=\"kindle:pos:fid:0000:off:");
                    output.extend_from_slice(&base32_buf);
                    output.extend_from_slice(b"\" ");
                } else {
                    output.extend_from_slice(name);
                    output.extend_from_slice(b"=\"");
                    output.extend_from_slice(value);
                    output.extend_from_slice(b"\" ");
                }
            }

            output.push(b'>');

            links.push(CollectedLink {
                target_file,
                fragment,
            });
            return;
        }
    }

    output.extend_from_slice(tag);
}

/// Extract attribute value from a tag
fn extract_attribute_value<'a>(tag: &'a [u8], attr_name: &[u8]) -> Option<&'a [u8]> {
    for (name, value) in AttributeIter::new(tag) {
        if name.eq_ignore_ascii_case(attr_name) {
            return Some(value);
        }
    }
    None
}

/// Iterator over attributes in a tag
struct AttributeIter<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> AttributeIter<'a> {
    fn new(tag: &'a [u8]) -> Self {
        // Skip tag name
        let mut pos = 0;
        while pos < tag.len() && tag[pos] != b' ' && tag[pos] != b'>' && tag[pos] != b'/' {
            pos += 1;
        }
        Self { data: tag, pos }
    }
}

impl<'a> Iterator for AttributeIter<'a> {
    type Item = (&'a [u8], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        // Skip whitespace
        while self.pos < self.data.len() && self.data[self.pos] == b' ' {
            self.pos += 1;
        }

        if self.pos >= self.data.len() || self.data[self.pos] == b'>' || self.data[self.pos] == b'/'
        {
            return None;
        }

        // Find attribute name end
        let name_start = self.pos;
        while self.pos < self.data.len()
            && self.data[self.pos] != b'='
            && self.data[self.pos] != b' '
            && self.data[self.pos] != b'>'
            && self.data[self.pos] != b'/'
        {
            self.pos += 1;
        }
        let name = &self.data[name_start..self.pos];

        // Skip to value
        if self.pos < self.data.len() && self.data[self.pos] == b'=' {
            self.pos += 1; // Skip '='

            // Get quote character
            if self.pos < self.data.len()
                && (self.data[self.pos] == b'"' || self.data[self.pos] == b'\'')
            {
                let quote = self.data[self.pos];
                self.pos += 1;
                let value_start = self.pos;

                // Find closing quote
                while self.pos < self.data.len() && self.data[self.pos] != quote {
                    self.pos += 1;
                }
                let value = &self.data[value_start..self.pos];

                if self.pos < self.data.len() {
                    self.pos += 1; // Skip closing quote
                }

                return Some((name, value));
            }
        }

        // Attribute without value
        Some((name, &[]))
    }
}

/// Resolve relative href against base directory
fn resolve_href(base_dir: &str, href: &str) -> String {
    if href.starts_with('/') {
        return href.trim_start_matches('/').to_string();
    }

    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').collect()
    };

    for segment in href.split('/') {
        match segment {
            ".." => {
                parts.pop();
            }
            "." | "" => {}
            s => parts.push(s),
        }
    }

    parts.join("/")
}

/// Rewrite CSS resource URLs and remove unusable font sources without
/// interpreting comments or strings as rules. Paths are relative to this sheet.
pub fn rewrite_css_references_fast(
    css: &[u8],
    css_href: &str,
    resource_map: &HashMap<String, usize>,
) -> Vec<u8> {
    writer_css::rewrite(css, css_href, resource_map)
}

/// Result of aid attribute insertion
pub struct AidInsertResult {
    /// The HTML with aid attributes added
    pub html: Vec<u8>,
    /// Mapping of original byte position -> aid for filepos resolution
    pub position_map: Vec<(usize, String)>,
}

/// Strip EPUB-specific decorations from HTML, following the existing KF8
/// compatibility policy. SVG subtrees and their inherited namespace bindings
/// are preserved: stripping these breaks SVG image references and geometry.
/// Footnote-related `epub:type` values (`footnote`, `noteref`, `endnote`,
/// `rearnote`) and `xmlns:epub` are also kept when present.
pub fn strip_xml_namespaces(html: &[u8]) -> Vec<u8> {
    let keep_epub_footnotes = has_footnote_epub_type(html);
    let mut out = Vec::with_capacity(html.len());
    let mut pos = 0;
    let context = writer_svg::context(html);
    let namespaces = context.as_ref().map(|(_, prefixes)| prefixes);
    let mut svg_spans = context
        .as_ref()
        .map(|(spans, _)| spans.as_slice())
        .unwrap_or_default()
        .iter()
        .peekable();

    while pos < html.len() {
        let Some(rel) = memchr::memchr(b'<', &html[pos..]) else {
            out.extend_from_slice(&html[pos..]);
            break;
        };
        let tag_start = pos + rel;
        out.extend_from_slice(&html[pos..tag_start]);

        // SVG is a different namespace with meaningful xml:base, ARIA and
        // prefixed attributes. Keep the entire subtree intact.
        if svg_spans.peek().is_some_and(|span| span.start == tag_start) {
            let span = svg_spans.next().unwrap();
            out.extend_from_slice(&html[span.clone()]);
            pos = span.end;
            continue;
        }

        // Closing tags, comments, processing instructions: copy unchanged.
        // DOCTYPE declarations: drop entirely — Kindle's HTML5 parser refuses
        // to load external DTDs (e.g. XHTML 1.1's
        // `http://www.w3.org/TR/xhtml11/DTD/xhtml11.dtd`) and calibre's KF8
        // writer never emits a DOCTYPE for the same reason.
        if matches!(
            html.get(tag_start + 1),
            Some(&b'/') | Some(&b'!') | Some(&b'?')
        ) {
            let Some(end_rel) = memchr::memchr(b'>', &html[tag_start..]) else {
                out.extend_from_slice(&html[tag_start..]);
                break;
            };
            let tag_end = tag_start + end_rel + 1;
            let is_doctype = html
                .get(tag_start + 2..tag_start + 9)
                .is_some_and(|s| s.eq_ignore_ascii_case(b"DOCTYPE"));
            if !is_doctype {
                out.extend_from_slice(&html[tag_start..tag_end]);
            }
            pos = tag_end;
            continue;
        }

        // Find tag end. Honor quoted attribute values so a `>` inside a value
        // doesn't terminate early.
        let mut i = tag_start + 1;
        let mut in_quote: Option<u8> = None;
        while i < html.len() {
            let c = html[i];
            match in_quote {
                Some(q) if c == q => in_quote = None,
                None => match c {
                    b'"' | b'\'' => in_quote = Some(c),
                    b'>' => break,
                    _ => {}
                },
                _ => {}
            }
            i += 1;
        }
        if i >= html.len() {
            out.extend_from_slice(&html[tag_start..]);
            break;
        }
        let tag_end = i + 1;

        out.push(b'<');
        let mut p = tag_start + 1;

        // Copy tag name (up to first whitespace, `/`, or `>`).
        while p < tag_end - 1
            && !matches!(
                html[p],
                b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/' | b'>'
            )
        {
            out.push(html[p]);
            p += 1;
        }

        // Walk attributes. For each, decide keep vs drop based on its name.
        while p < tag_end - 1 {
            // Copy whitespace.
            let ws_start = p;
            while p < tag_end - 1 && matches!(html[p], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c') {
                p += 1;
            }
            if p >= tag_end - 1 {
                out.extend_from_slice(&html[ws_start..p]);
                break;
            }
            // Self-close or end of tag.
            if html[p] == b'/' || html[p] == b'>' {
                out.extend_from_slice(&html[ws_start..p]);
                break;
            }

            // Parse attribute name.
            let name_start = p;
            while p < tag_end - 1
                && !matches!(
                    html[p],
                    b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'=' | b'/' | b'>'
                )
            {
                p += 1;
            }
            let name = &html[name_start..p];

            // Parse optional value.
            let value_end = if p < tag_end - 1 && html[p] == b'=' {
                p += 1;
                // Skip whitespace before value.
                while p < tag_end - 1 && matches!(html[p], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c') {
                    p += 1;
                }
                if p < tag_end - 1 && (html[p] == b'"' || html[p] == b'\'') {
                    let q = html[p];
                    p += 1;
                    while p < tag_end - 1 && html[p] != q {
                        p += 1;
                    }
                    if p < tag_end - 1 {
                        p += 1; // consume closing quote
                    }
                } else {
                    // Unquoted value: read until whitespace, `/`, or `>`.
                    while p < tag_end - 1
                        && !matches!(
                            html[p],
                            b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/' | b'>'
                        )
                    {
                        p += 1;
                    }
                }
                p
            } else {
                p
            };

            // Decide whether to drop this attribute.
            let attr_slice = &html[name_start..value_end];
            let needed_namespace = name.strip_prefix(b"xmlns:").is_some_and(|prefix| {
                // If parsing failed, don't introduce unbound prefixes by
                // deleting declarations whose use we couldn't establish.
                namespaces.is_none_or(|names| {
                    std::str::from_utf8(prefix).is_ok_and(|p| names.contains(p))
                })
            });
            let drop = !needed_namespace && should_drop_attr(name, attr_slice, keep_epub_footnotes);

            if !drop {
                out.extend_from_slice(&html[ws_start..value_end]);
            }
        }

        // Copy whatever's left of the tag (self-close marker, `>`).
        out.extend_from_slice(&html[p..tag_end]);
        pos = tag_end;
    }

    out
}

fn has_footnote_epub_type(html: &[u8]) -> bool {
    if memmem::find(html, b"epub:type").is_none() {
        return false;
    }
    memmem::find(html, b"footnote").is_some()
        || memmem::find(html, b"noteref").is_some()
        || memmem::find(html, b"endnote").is_some()
        || memmem::find(html, b"rearnote").is_some()
}

fn is_footnote_epub_type_attr(attr_slice: &[u8]) -> bool {
    let Some(eq) = memchr::memchr(b'=', attr_slice) else {
        return false;
    };
    let val = attr_slice[eq + 1..].trim_with(|c| c == '"' || c == '\'' || c.is_ascii_whitespace());
    val.split(|b| b.is_ascii_whitespace()).any(|t| {
        t.eq_ignore_ascii_case(b"footnote")
            || t.eq_ignore_ascii_case(b"noteref")
            || t.eq_ignore_ascii_case(b"endnote")
            || t.eq_ignore_ascii_case(b"rearnote")
    })
}

fn should_drop_attr(name: &[u8], attr_slice: &[u8], keep_epub_footnotes: bool) -> bool {
    if keep_epub_footnotes {
        if name.eq_ignore_ascii_case(b"xmlns:epub") {
            return false;
        }
        if name.eq_ignore_ascii_case(b"epub:type") && is_footnote_epub_type_attr(attr_slice) {
            return false;
        }
    }
    if name.starts_with(b"xmlns:") {
        return true;
    }
    // An SVG below this element can inherit the base URL.
    if name == b"xml:base" {
        return false;
    }
    // Drop attributes with these prefixes.
    const DROP_PREFIXES: &[&[u8]] = &[
        b"epub:",
        b"opf:",
        b"dc:",
        b"dcterms:",
        b"xsi:",
        b"xml:",
        // ARIA — Kindle's KF8 parser doesn't implement WAI-ARIA, and
        // ARIA-DPUB role values (`doc-noteref`, `doc-chapter`, etc.) come
        // from the same EPUB3 vocabulary family as `epub:type`. Standard
        // Ebooks files emit them on every link/section. Stripping them
        // here matches the same hypothesis that motivated stripping
        // `epub:type`: same firmware sensitivity class.
        b"aria-",
    ];
    for prefix in DROP_PREFIXES {
        if name.len() > prefix.len() && name[..prefix.len()].eq_ignore_ascii_case(prefix) {
            return true;
        }
    }
    // Bare `role="..."` (no prefix). Drop too — same reasoning as above.
    if name.eq_ignore_ascii_case(b"role") {
        return true;
    }
    false
}

/// Optimized aid attribute insertion using byte operations
///
/// Returns the transformed HTML and a position map for filepos resolution.
pub fn add_aid_attributes_fast(
    html: &[u8],
    file_href: &str,
    aid_counter: &mut u32,
    id_map: &mut HashMap<(String, String), String>,
) -> AidInsertResult {
    use super::skeleton::AID_ABLE_TAGS;

    let mut output = Vec::with_capacity(html.len() + html.len() / 5); // ~20% overhead for aids
    let mut position_map = Vec::new();
    let mut pos = 0;

    while pos < html.len() {
        // Find next '<'
        if let Some(tag_start_rel) = memchr::memchr(b'<', &html[pos..]) {
            let tag_start = pos + tag_start_rel;

            // Copy content before tag
            output.extend_from_slice(&html[pos..tag_start]);

            // Check if this is a closing tag or comment
            if html.get(tag_start + 1) == Some(&b'/')
                || html.get(tag_start + 1) == Some(&b'!')
                || html.get(tag_start + 1) == Some(&b'?')
            {
                // Find end and copy as-is
                if let Some(tag_end_rel) = memchr::memchr(b'>', &html[tag_start..]) {
                    let tag_end = tag_start + tag_end_rel + 1;
                    output.extend_from_slice(&html[tag_start..tag_end]);
                    pos = tag_end;
                } else {
                    output.extend_from_slice(&html[tag_start..]);
                    break;
                }
                continue;
            }

            // Find tag name end
            let mut name_end = tag_start + 1;
            while name_end < html.len()
                && html[name_end] != b' '
                && html[name_end] != b'\t'
                && html[name_end] != b'\n'
                && html[name_end] != b'\r'
                && html[name_end] != b'\x0c'
                && html[name_end] != b'>'
                && html[name_end] != b'/'
            {
                name_end += 1;
            }

            let tag_name = &html[tag_start + 1..name_end];

            // Check if this is an aidable tag
            let tag_name_lower = tag_name.to_ascii_lowercase();
            let is_aidable = AID_ABLE_TAGS
                .iter()
                .any(|&t| t.as_bytes() == tag_name_lower.as_slice());

            // Find tag end
            if let Some(tag_end_rel) = memchr::memchr(b'>', &html[tag_start..]) {
                let tag_end = tag_start + tag_end_rel + 1;
                let tag = &html[tag_start..tag_end];

                if is_aidable && tag.find(b"aid=").is_none() {
                    // Generate aid
                    let mut aid_buf = [0u8; 4];
                    write_base32_4(*aid_counter as usize, &mut aid_buf);
                    let aid_str = std::str::from_utf8(&aid_buf).unwrap().to_string();
                    *aid_counter += 1;

                    // Record original position -> aid mapping for filepos resolution
                    position_map.push((tag_start, aid_str.clone()));

                    // Extract id if present
                    if let Some(id_value) = extract_attribute_value(tag, b"id") {
                        let id_str = String::from_utf8_lossy(id_value).to_string();
                        id_map.insert((file_href.to_string(), id_str), aid_str.clone());
                    }

                    // For body tag, also map empty fragment
                    if tag_name_lower == b"body" {
                        id_map.insert((file_href.to_string(), String::new()), aid_str.clone());
                    }

                    // Write tag with aid
                    output.push(b'<');
                    output.extend_from_slice(tag_name);

                    // Check if there are attributes or whitespace after tag name
                    // tag_end points to the character AFTER '>', so tag_end - 1 is '>'
                    let is_self_closing = tag.ends_with(b"/>");
                    // For self-closing tags, exclude the trailing "/" from attributes
                    let attr_end = if is_self_closing {
                        tag_end - 2 // Before "/>"
                    } else {
                        tag_end - 1 // Before ">"
                    };

                    if name_end < attr_end {
                        // Copy existing attributes/whitespace, preserving format
                        // This handles <div class="..."> and <div\nclass="...">
                        output.extend_from_slice(&html[name_end..attr_end]);
                        output.extend_from_slice(b" aid=\"");
                    } else {
                        // No attributes, just add aid
                        output.extend_from_slice(b" aid=\"");
                    }
                    output.extend_from_slice(&aid_buf);
                    output.push(b'"');

                    // Copy closing
                    if is_self_closing {
                        output.extend_from_slice(b"/>");
                    } else {
                        output.push(b'>');
                    }
                } else {
                    output.extend_from_slice(tag);
                }

                pos = tag_end;
            } else {
                output.extend_from_slice(&html[tag_start..]);
                break;
            }
        } else {
            // No more tags
            output.extend_from_slice(&html[pos..]);
            break;
        }
    }

    AidInsertResult {
        html: output,
        position_map,
    }
}

/// Move inline `<aside epub:type="footnote" id="...">...</aside>` elements out
/// of the body flow and append them at the end of `</body>` (in document order).
///
/// EPUB3 / Duokan readers hide `<aside epub:type="footnote">` from normal flow
/// and show it as a popup, so publishers often place the `<aside>` directly
/// above the paragraph that cites it. Kindle's KF8 and KFX renderers do not
/// hide inline `<aside>` elements in reading flow, so every note appears above
/// its citing paragraph.
///
/// Trailing endnotes (with no substantive opening tags or text after them
/// before `</body>`) are left untouched. When a relocated note contains no
/// `<a>` link, its matching same-file `<a href="#id">` is given a unique `id`
/// (if it lacks one) and a minimal `<a href="#ref_id">↑</a> ` backlink is
/// prepended inside the first `<li>`/`<p>` (or after `<aside ...>`).
pub fn relocate_inline_footnotes(html: &[u8]) -> Vec<u8> {
    if memmem::find(html, b"footnote").is_none() || memmem::find(html, b"<aside").is_none() {
        return html.to_vec();
    }
    let Some((body_start, body_end)) = find_body_bounds(html) else {
        return html.to_vec();
    };

    struct FootnoteAside {
        start: usize,
        end: usize,
        id: String,
    }
    let mut asides: Vec<FootnoteAside> = Vec::new();
    let mut last_non_footnote_end: usize = body_start;
    let mut i = body_start;
    while i < body_end {
        let Some(rel) = memchr::memchr(b'<', &html[i..body_end]) else {
            if html[i..body_end].iter().any(|b| !b.is_ascii_whitespace()) {
                last_non_footnote_end = body_end;
            }
            break;
        };
        let ts = i + rel;
        if html[i..ts].iter().any(|b| !b.is_ascii_whitespace()) {
            last_non_footnote_end = ts;
        }
        if html[ts..body_end].starts_with(b"<!--") {
            let end = memmem::find(&html[ts + 4..body_end], b"-->")
                .map(|r| ts + 4 + r + 3)
                .unwrap_or(body_end);
            i = end;
            continue;
        }
        let Some(te) = find_tag_end(&html[..body_end], ts) else {
            break;
        };
        let tag = &html[ts..te];
        let (is_close, name) = parse_tag_name(tag);
        if !is_close && name.eq_ignore_ascii_case(b"aside") {
            let aside_end = if tag.ends_with(b"/>") {
                te
            } else {
                let mut depth = 1usize;
                let mut j = te;
                let mut found_end = te;
                while j < body_end {
                    let Some(r2) = memchr::memchr(b'<', &html[j..body_end]) else {
                        break;
                    };
                    let s2 = j + r2;
                    if html[s2..body_end].starts_with(b"<!--") {
                        j = memmem::find(&html[s2 + 4..body_end], b"-->")
                            .map(|r| s2 + 4 + r + 3)
                            .unwrap_or(body_end);
                        continue;
                    }
                    let Some(e2) = find_tag_end(&html[..body_end], s2) else {
                        break;
                    };
                    let t2 = &html[s2..e2];
                    let (c2, n2) = parse_tag_name(t2);
                    if n2.eq_ignore_ascii_case(b"aside") && !t2.ends_with(b"/>") {
                        if c2 {
                            depth -= 1;
                            if depth == 0 {
                                found_end = e2;
                                break;
                            }
                        } else {
                            depth += 1;
                        }
                    }
                    j = e2;
                }
                found_end
            };

            if has_epub_type_token(tag, b"footnote")
                && let Some(id_bytes) = extract_attr_ws(tag, b"id")
                && !id_bytes.is_empty()
            {
                asides.push(FootnoteAside {
                    start: ts,
                    end: aside_end,
                    id: String::from_utf8_lossy(id_bytes).to_string(),
                });
                i = aside_end;
                continue;
            }
            last_non_footnote_end = aside_end;
            i = aside_end;
            continue;
        }
        if !is_close {
            last_non_footnote_end = te;
        }
        i = te;
    }

    let to_move: Vec<&FootnoteAside> = asides
        .iter()
        .filter(|a| a.start < last_non_footnote_end)
        .collect();
    if to_move.is_empty() {
        return html.to_vec();
    }

    let mut removed_ranges: Vec<(usize, usize)> =
        to_move.iter().map(|a| (a.start, a.end)).collect();
    removed_ranges.sort_by_key(|r| r.0);

    let mut body_without_asides = Vec::with_capacity(html.len());
    let mut pos = 0;
    for &(s, e) in &removed_ranges {
        body_without_asides.extend_from_slice(&html[pos..s]);
        pos = e;
    }
    body_without_asides.extend_from_slice(&html[pos..body_end]);

    let mut existing_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut scan = 0;
    while let Some(rel) = memchr::memchr(b'<', &body_without_asides[scan..]) {
        let ts = scan + rel;
        if body_without_asides[ts..].starts_with(b"<!--") {
            scan = memmem::find(&body_without_asides[ts + 4..], b"-->")
                .map(|r| ts + 4 + r + 3)
                .unwrap_or(body_without_asides.len());
            continue;
        }
        let Some(te) = find_tag_end(&body_without_asides, ts) else {
            break;
        };
        let tag = &body_without_asides[ts..te];
        if !tag.starts_with(b"</")
            && let Some(id_val) = extract_attr_ws(tag, b"id")
        {
            existing_ids.insert(String::from_utf8_lossy(id_val).to_string());
        }
        scan = te;
    }
    for a in &to_move {
        existing_ids.insert(a.id.clone());
    }

    let mut ref_anchors: HashMap<String, (usize, usize, Option<String>)> = HashMap::new();
    scan = 0;
    while let Some(rel) = memchr::memchr(b'<', &body_without_asides[scan..]) {
        let ts = scan + rel;
        if body_without_asides[ts..].starts_with(b"<!--") {
            scan = memmem::find(&body_without_asides[ts + 4..], b"-->")
                .map(|r| ts + 4 + r + 3)
                .unwrap_or(body_without_asides.len());
            continue;
        }
        let Some(te) = find_tag_end(&body_without_asides, ts) else {
            break;
        };
        let tag = &body_without_asides[ts..te];
        let (is_close, name) = parse_tag_name(tag);
        if !is_close
            && name.eq_ignore_ascii_case(b"a")
            && let Some(href) = extract_attr_ws(tag, b"href")
            && let Some(frag) = href.strip_prefix(b"#")
            && !frag.is_empty()
        {
            let frag_s = String::from_utf8_lossy(frag).to_string();
            let existing_id =
                extract_attr_ws(tag, b"id").map(|b| String::from_utf8_lossy(b).to_string());
            ref_anchors.entry(frag_s).or_insert((ts, te, existing_id));
        }
        scan = te;
    }

    let mut anchor_id_injections: Vec<(usize, String)> = Vec::new();
    let mut relocated_blocks: Vec<Vec<u8>> = Vec::with_capacity(to_move.len());
    for a in &to_move {
        let raw_aside = &html[a.start..a.end];
        let has_inner_link = memmem::find(raw_aside, b"<a ").is_some()
            || memmem::find(raw_aside, b"<a\t").is_some()
            || memmem::find(raw_aside, b"<a\n").is_some();
        if has_inner_link {
            relocated_blocks.push(raw_aside.to_vec());
            continue;
        }
        let Some(&(ats, ate, ref existing_id)) = ref_anchors.get(&a.id) else {
            relocated_blocks.push(raw_aside.to_vec());
            continue;
        };
        let ref_id = if let Some(id) = existing_id {
            id.clone()
        } else {
            let base = format!("noteref-{}", a.id);
            let mut candidate = base.clone();
            let mut n = 2usize;
            while existing_ids.contains(&candidate) {
                candidate = format!("{base}-{n}");
                n += 1;
            }
            existing_ids.insert(candidate.clone());
            let atag = &body_without_asides[ats..ate];
            let insert_pos = if atag.ends_with(b"/>") {
                ate - 2
            } else {
                ate - 1
            };
            anchor_id_injections.push((insert_pos, candidate.clone()));
            candidate
        };
        relocated_blocks.push(insert_footnote_backlink(raw_aside, &ref_id));
    }

    anchor_id_injections.sort_by_key(|(p, _)| *p);
    let mut out = Vec::with_capacity(html.len() + relocated_blocks.len() * 48);
    let mut p = 0;
    for (ins_pos, id_val) in anchor_id_injections {
        out.extend_from_slice(&body_without_asides[p..ins_pos]);
        out.extend_from_slice(b" id=\"");
        out.extend_from_slice(id_val.as_bytes());
        out.push(b'"');
        p = ins_pos;
    }
    out.extend_from_slice(&body_without_asides[p..]);

    out.push(b'\n');
    for block in &relocated_blocks {
        out.extend_from_slice(block);
        out.push(b'\n');
    }
    out.extend_from_slice(&html[body_end..]);
    out
}

fn find_tag_end(html: &[u8], tag_start: usize) -> Option<usize> {
    let mut i = tag_start + 1;
    let mut in_quote: Option<u8> = None;
    while i < html.len() {
        let c = html[i];
        match in_quote {
            Some(q) if c == q => in_quote = None,
            None => match c {
                b'"' | b'\'' => in_quote = Some(c),
                b'>' => return Some(i + 1),
                _ => {}
            },
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_tag_name(tag: &[u8]) -> (bool, &[u8]) {
    let (is_close, mut i) = if tag.starts_with(b"</") {
        (true, 2)
    } else {
        (false, 1)
    };
    while i < tag.len() && tag[i].is_ascii_whitespace() {
        i += 1;
    }
    let start = i;
    while i < tag.len() && !tag[i].is_ascii_whitespace() && tag[i] != b'>' && tag[i] != b'/' {
        i += 1;
    }
    (is_close, &tag[start..i])
}

fn extract_attr_ws<'a>(tag: &'a [u8], attr_name: &[u8]) -> Option<&'a [u8]> {
    let (_, name) = parse_tag_name(tag);
    let name_end = (name.as_ptr() as usize) - (tag.as_ptr() as usize) + name.len();
    let mut p = name_end;
    let limit = tag.len().saturating_sub(1);
    while p < limit {
        while p < limit && tag[p].is_ascii_whitespace() {
            p += 1;
        }
        if p >= limit || tag[p] == b'/' || tag[p] == b'>' {
            break;
        }
        let ns = p;
        while p < limit && !tag[p].is_ascii_whitespace() && !matches!(tag[p], b'=' | b'/' | b'>') {
            p += 1;
        }
        let aname = &tag[ns..p];
        while p < limit && tag[p].is_ascii_whitespace() {
            p += 1;
        }
        let val = if p < limit && tag[p] == b'=' {
            p += 1;
            while p < limit && tag[p].is_ascii_whitespace() {
                p += 1;
            }
            if p < limit && (tag[p] == b'"' || tag[p] == b'\'') {
                let q = tag[p];
                p += 1;
                let vs = p;
                while p < limit && tag[p] != q {
                    p += 1;
                }
                let v = &tag[vs..p];
                if p < limit {
                    p += 1;
                }
                v
            } else {
                let vs = p;
                while p < limit && !tag[p].is_ascii_whitespace() && tag[p] != b'/' && tag[p] != b'>'
                {
                    p += 1;
                }
                &tag[vs..p]
            }
        } else {
            &[]
        };
        if aname.eq_ignore_ascii_case(attr_name) {
            return Some(val);
        }
    }
    None
}

fn has_epub_type_token(tag: &[u8], token: &[u8]) -> bool {
    let Some(val) = extract_attr_ws(tag, b"epub:type") else {
        return false;
    };
    val.split(|b| b.is_ascii_whitespace())
        .any(|t| t.eq_ignore_ascii_case(token))
}

fn find_body_bounds(html: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    let mut body_content_start = None;
    let mut body_close_start = None;
    while let Some(rel) = memchr::memchr(b'<', &html[i..]) {
        let ts = i + rel;
        if html[ts..].starts_with(b"<!--") {
            let end = memmem::find(&html[ts + 4..], b"-->")
                .map(|r| ts + 4 + r + 3)
                .unwrap_or(html.len());
            i = end;
            continue;
        }
        let Some(te) = find_tag_end(html, ts) else {
            break;
        };
        let (is_close, name) = parse_tag_name(&html[ts..te]);
        if !is_close && body_content_start.is_none() && name.eq_ignore_ascii_case(b"body") {
            body_content_start = Some(te);
        } else if is_close && body_content_start.is_some() && name.eq_ignore_ascii_case(b"body") {
            body_close_start = Some(ts);
        }
        i = te;
    }
    Some((body_content_start?, body_close_start?))
}

fn insert_footnote_backlink(aside: &[u8], ref_id: &str) -> Vec<u8> {
    let open_end = find_tag_end(aside, 0).unwrap_or(aside.len());
    let mut insert_at = open_end;
    let mut i = open_end;
    while let Some(rel) = memchr::memchr(b'<', &aside[i..]) {
        let ts = i + rel;
        if aside[ts..].starts_with(b"<!--") {
            let end = memmem::find(&aside[ts + 4..], b"-->")
                .map(|r| ts + 4 + r + 3)
                .unwrap_or(aside.len());
            i = end;
            continue;
        }
        let Some(te) = find_tag_end(aside, ts) else {
            break;
        };
        let (is_close, name) = parse_tag_name(&aside[ts..te]);
        if !is_close && (name.eq_ignore_ascii_case(b"li") || name.eq_ignore_ascii_case(b"p")) {
            insert_at = te;
            break;
        }
        i = te;
    }
    let mut out = Vec::with_capacity(aside.len() + ref_id.len() + 24);
    out.extend_from_slice(&aside[..insert_at]);
    out.extend_from_slice(b"<a href=\"#");
    out.extend_from_slice(ref_id.as_bytes());
    out.extend_from_slice(b"\">\xe2\x86\x91</a> ");
    out.extend_from_slice(&aside[insert_at..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_write_base32_4() {
        let mut buf = [0u8; 4];
        write_base32_4(0, &mut buf);
        assert_eq!(&buf, b"0000");

        write_base32_4(1, &mut buf);
        assert_eq!(&buf, b"0001");

        write_base32_4(32, &mut buf);
        assert_eq!(&buf, b"0010");
    }

    #[test]
    fn test_attribute_iter() {
        let tag = b"<img src=\"test.jpg\" alt=\"hello\" />";
        let attrs: Vec<_> = AttributeIter::new(tag).collect();
        assert_eq!(attrs.len(), 2);
        assert_eq!(attrs[0].0, b"src");
        assert_eq!(attrs[0].1, b"test.jpg");
    }

    #[test]
    fn test_resolve_href() {
        assert_eq!(
            resolve_href("chapter", "../images/test.jpg"),
            "images/test.jpg"
        );
        assert_eq!(resolve_href("", "test.html"), "test.html");
    }

    #[test]
    fn test_add_aid_self_closing() {
        use bstr::ByteSlice;

        let html = b"<a id=\"tp\"/>";
        let mut aid_counter = 0u32;
        let mut id_map = HashMap::new();
        let result = add_aid_attributes_fast(html, "test.html", &mut aid_counter, &mut id_map);
        let result_str = String::from_utf8_lossy(&result.html);

        // Should produce <a id="tp" aid="0000"/> not <a id="tp"/ aid="0000"/>
        assert!(
            result_str.contains("id=\"tp\" aid="),
            "aid should come after id, not after /: {result_str}"
        );
        assert!(
            !result_str.contains("\"/ aid"),
            "should not have stray / before aid: {result_str}"
        );
        assert!(
            result.html.ends_with_str(b"/>"),
            "should end with />: {result_str}"
        );
    }

    #[test]
    fn test_css_drops_font_face_without_embedded_font() {
        let mut resource_map = HashMap::new();
        resource_map.insert("Fonts/real.ttf".to_string(), 3);
        let css = b"@font-face { font-family: \"gone\"; src: local(\"SimSun\"), url(../Fonts/missing.ttf); }\n\
            @font-face { font-family: \"real\"; src: url(../Fonts/real.ttf); }\n\
            p { font-family: gone; }";
        let out = String::from_utf8(rewrite_css_references_fast(
            css,
            "Styles/style.css",
            &resource_map,
        ))
        .unwrap();
        assert!(!out.contains("missing.ttf"), "{out}");
        assert!(!out.contains("\"gone\""), "{out}");
        assert!(out.contains("url(kindle:embed:0003)"), "{out}");
        assert!(out.contains("p { font-family: gone; }"), "{out}");
    }

    #[test]
    fn svg_without_a_resolved_resource_is_unchanged() {
        let html = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><image width="10" height="10" xlink:href="../Images/cover.jpg"/></svg>"#;
        assert_eq!(
            writer_svg::rewrite_image_references(html, "c.xhtml", &HashMap::new(), &HashMap::new()),
            html
        );
    }

    #[test]
    fn relocate_inline_footnotes_moves_aside_and_adds_backlink() {
        let html = br##"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><body><div><aside epub:type="footnote" id="fn-1"><ol><li>note text</li></ol></aside><p>body <sup><a epub:type="noteref" href="#fn-1">1</a></sup></p></div></body></html>"##;
        let out = String::from_utf8(relocate_inline_footnotes(html)).unwrap();
        let p_pos = out.find("<p>body").unwrap();
        let aside_pos = out
            .find("<aside epub:type=\"footnote\" id=\"fn-1\">")
            .unwrap();
        let body_end = out.find("</body>").unwrap();
        assert!(p_pos < aside_pos, "aside should follow body text: {out}");
        assert!(
            aside_pos < body_end,
            "aside should stay inside </body>: {out}"
        );
        assert!(out.contains("id=\"noteref-fn-1\""), "{out}");
        assert!(
            out.contains("<a href=\"#noteref-fn-1\">↑</a> note text"),
            "{out}"
        );
    }

    #[test]
    fn relocate_inline_footnotes_keeps_trailing_endnotes() {
        let html = br#"<html><body><p>notes intro</p><aside epub:type="footnote" id="fn-1"><p><a href="ch1.xhtml#ref1">[1]</a> note</p></aside><aside epub:type="footnote" id="fn-2"><p><a href="ch1.xhtml#ref2">[2]</a> note 2</p></aside></body></html>"#;
        assert_eq!(relocate_inline_footnotes(html), html.to_vec());
    }

    #[test]
    fn strip_xml_namespaces_preserves_epub_footnote_semantics() {
        let html = br##"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops" xml:lang="zh"><body epub:type="bodymatter"><p><a epub:type="noteref" href="#fn1" role="doc-noteref">1</a></p><aside epub:type="footnote" id="fn1"><p>note</p></aside></body></html>"##;
        let out = String::from_utf8(strip_xml_namespaces(html)).unwrap();
        assert!(
            out.contains("xmlns:epub=\"http://www.idpf.org/2007/ops\""),
            "{out}"
        );
        assert!(out.contains("epub:type=\"noteref\""), "{out}");
        assert!(out.contains("epub:type=\"footnote\""), "{out}");
        assert!(!out.contains("xml:lang"), "{out}");
        assert!(!out.contains("bodymatter"), "{out}");
        assert!(!out.contains("role="), "{out}");
    }
}

#[cfg(test)]
#[path = "writer_regressions.rs"]
mod writer_regressions;
