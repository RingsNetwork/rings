use std::cell::Cell;
use std::cell::RefCell;
use std::error::Error;

use lol_html::element;
use lol_html::end;
use lol_html::errors::RewritingError;
use lol_html::html_content::ContentType;
use lol_html::html_content::Element;
use lol_html::html_content::TextChunk;
use lol_html::text;
use lol_html::HandlerTypes;
use lol_html::HtmlRewriter;
use lol_html::RewriteStrSettings;
use url::Url;

use crate::error::Result;
use crate::error::WebviewError;
use crate::url::GatewayPrefix;

mod budget;
mod srcset;

use self::budget::bounded_value;
use self::budget::response_body_too_large;
use self::budget::BoundedString;
use self::srcset::visit_srcset_candidates;
use self::srcset::SrcsetCandidate;

/// Maximum nested `iframe[srcdoc]` recursion depth permitted during HTML rewriting.
const MAX_SRCDOC_NESTING_DEPTH: u8 = 8;

/// Context required to rewrite one target document or stylesheet.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RewriteContext {
    /// Route prefix used to encode rewritten upstream URLs.
    gateway_prefix: GatewayPrefix,
    /// Base URL of the document or stylesheet being rewritten.
    document_url: Url,
    /// Optional runtime bootstrap script injected into HTML/XHTML documents.
    bootstrap_script: Option<String>,
    /// Serialization syntax used when wrapping the injected bootstrap script.
    bootstrap_serialization: BootstrapSerialization,
    /// Current `iframe[srcdoc]` nesting depth.
    srcdoc_depth: u8,
}

/// Markup serialization mode for injected bootstrap `<script>` elements.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum BootstrapSerialization {
    /// Standard HTML `<script>` element text.
    #[default]
    Html,
    /// XML-safe XHTML `<script>` element wrapped in a CDATA section.
    Xhtml,
}

impl RewriteContext {
    /// Build a rewrite context for `document_url`.
    pub fn new(gateway_prefix: GatewayPrefix, document_url: Url) -> Self {
        Self {
            gateway_prefix,
            document_url,
            bootstrap_script: None,
            bootstrap_serialization: BootstrapSerialization::Html,
            srcdoc_depth: 0,
        }
    }

    /// Attach a bootstrap runtime script to inject into HTML documents.
    pub fn with_bootstrap_script(mut self, script: impl Into<String>) -> Self {
        self.bootstrap_script = Some(script.into());
        self.bootstrap_serialization = BootstrapSerialization::Html;
        self
    }

    /// Attach a bootstrap runtime to an XHTML document without permitting a second-root
    /// fallback. The raw script remains available to nested HTML `srcdoc` rewrites.
    pub(crate) fn with_xhtml_bootstrap_script(mut self, script: impl Into<String>) -> Self {
        self.bootstrap_script = Some(script.into());
        self.bootstrap_serialization = BootstrapSerialization::Xhtml;
        self
    }

    /// Rewrite one HTML document body.
    #[cfg(test)]
    pub fn rewrite_html(&self, html: &str) -> Result<String> {
        self.rewrite_html_with_limit(html, usize::MAX)
    }

    /// Rewrite one HTML or XHTML document body while enforcing an output byte budget `limit`.
    pub(crate) fn rewrite_html_with_limit(&self, html: &str, limit: usize) -> Result<String> {
        let bootstrap = self
            .bootstrap_script
            .as_ref()
            .map(|script| bootstrap_tag(script, self.bootstrap_serialization));
        let injected = Cell::new(bootstrap.is_none());
        let allow_document_fallback = self.bootstrap_serialization == BootstrapSerialization::Html;
        let inject_into_body = self.bootstrap_serialization == BootstrapSerialization::Xhtml;
        let html_state = HtmlRewriteState::new(
            &self.gateway_prefix,
            self.document_url.clone(),
            self.bootstrap_script.as_deref(),
            limit,
            self.srcdoc_depth,
        );
        let style_text = RefCell::new(String::new());
        let settings = RewriteStrSettings::new()
            .append_element_content_handler(element!("*", |element| {
                rewrite_html_element(element, &html_state)?;
                if !injected.get() {
                    if let Some(tag) = bootstrap.as_deref() {
                        let tag_name = element.tag_name();
                        let local = xml_local_name(tag_name.as_str());
                        if local.eq_ignore_ascii_case("head")
                            || (inject_into_body && local.eq_ignore_ascii_case("body"))
                        {
                            element.prepend(tag, ContentType::Html);
                            injected.set(true);
                        } else if local.eq_ignore_ascii_case("script") {
                            element.before(tag, ContentType::Html);
                            injected.set(true);
                        }
                    }
                }
                Ok(())
            }))
            .append_element_content_handler(text!("style", |text| {
                rewrite_style_text(text, &html_state, &style_text)?;
                Ok(())
            }))
            .append_document_content_handler(end!(|end| {
                if allow_document_fallback && !injected.get() {
                    if let Some(tag) = bootstrap.as_deref() {
                        end.append(tag, ContentType::Html);
                        injected.set(true);
                    }
                }
                Ok(())
            }));
        let mut output = Vec::with_capacity(html.len().min(limit));
        let mut overflow_actual = None;
        {
            let mut rewriter = HtmlRewriter::new(settings.into(), |chunk: &[u8]| {
                if overflow_actual.is_some() {
                    return;
                }
                let actual = output.len().saturating_add(chunk.len());
                if actual > limit {
                    overflow_actual = Some(actual);
                } else {
                    output.extend_from_slice(chunk);
                }
            });
            rewriter
                .write(html.as_bytes())
                .and_then(|()| rewriter.end())
                .map_err(map_html_rewrite_error)?;
        }
        if let Some(actual) = overflow_actual {
            return Err(response_body_too_large(actual, limit));
        }
        String::from_utf8(output).map_err(|error| {
            WebviewError::Render(format!("HTML rewrite emitted invalid UTF-8: {error}"))
        })
    }

    /// Rewrite one CSS stylesheet body.
    #[cfg(test)]
    pub fn rewrite_css(&self, css: &str) -> Result<String> {
        self.rewrite_css_with_limit(css, usize::MAX)
    }

    /// Rewrite one CSS stylesheet body while enforcing an output byte budget `limit`.
    pub(crate) fn rewrite_css_with_limit(&self, css: &str, limit: usize) -> Result<String> {
        let imports = rewrite_css_imports(css, self, limit)?;
        let image_sets = rewrite_css_image_sets(&imports, self, limit)?;
        rewrite_css_urls(&image_sets, self, limit)
    }

    /// Rewrite one SVG document body, stripping active scripting, `foreignObject`, SMIL
    /// navigation animations, and `on*` event handler attributes because SVG documents do not
    /// receive the HTML runtime bootstrap.
    pub(crate) fn rewrite_svg_with_limit(&self, svg: &str, limit: usize) -> Result<String> {
        let html_state = HtmlRewriteState::new(
            &self.gateway_prefix,
            self.document_url.clone(),
            None,
            limit,
            self.srcdoc_depth,
        );
        let style_text = RefCell::new(String::new());
        let settings = RewriteStrSettings::new()
            .append_element_content_handler(element!("*", |element| {
                let tag = element.tag_name();
                if is_forbidden_svg_tag(tag.as_str()) {
                    element.remove();
                    return Ok(());
                }
                sanitize_svg_element_attributes(element)?;
                rewrite_html_element(element, &html_state)?;
                Ok(())
            }))
            .append_element_content_handler(text!("style", |text| {
                rewrite_style_text(text, &html_state, &style_text)?;
                Ok(())
            }));
        let mut output = Vec::with_capacity(svg.len().min(limit));
        let mut overflow_actual = None;
        {
            let mut rewriter = HtmlRewriter::new(settings.into(), |chunk: &[u8]| {
                if overflow_actual.is_some() {
                    return;
                }
                let actual = output.len().saturating_add(chunk.len());
                if actual > limit {
                    overflow_actual = Some(actual);
                } else {
                    output.extend_from_slice(chunk);
                }
            });
            rewriter
                .write(svg.as_bytes())
                .and_then(|()| rewriter.end())
                .map_err(map_html_rewrite_error)?;
        }
        if let Some(actual) = overflow_actual {
            return Err(response_body_too_large(actual, limit));
        }
        String::from_utf8(output).map_err(|error| {
            WebviewError::Render(format!("SVG rewrite emitted invalid UTF-8: {error}"))
        })
    }

    /// Resolve and rewrite one URL attribute or CSS reference against `self.document_url`.
    fn rewrite_url(&self, value: &str) -> Result<Option<String>> {
        self.gateway_prefix
            .rewrite_url_value(&self.document_url, value)
    }
}

/// Preserve typed handler failures while projecting parser/serializer failures into the WebView
/// rendering error algebra. This belongs to the HTML adapter, not the pure output-budget module.
fn map_html_rewrite_error(error: RewritingError) -> WebviewError {
    match error {
        RewritingError::ContentHandlerError(source) => match source.downcast::<WebviewError>() {
            Ok(error) => *error,
            Err(source) => WebviewError::Render(format!("HTML rewrite handler failed: {source}")),
        },
        error => WebviewError::Render(format!("HTML rewrite failed: {error}")),
    }
}

/// Mutable per-document state threaded through `lol_html` element and style handlers.
struct HtmlRewriteState<'a> {
    /// Gateway route prefix used to encode rewritten URLs.
    gateway_prefix: &'a GatewayPrefix,
    /// Effective base URL updated at most once by the first `<base href>`.
    current_base: RefCell<Url>,
    /// Whether a `<base href>` element has already updated `current_base`.
    base_href_seen: Cell<bool>,
    /// Optional raw bootstrap script propagated into nested `srcdoc` frames.
    bootstrap_script: Option<&'a str>,
    /// Maximum rewritten output size in bytes.
    output_limit: usize,
    /// Current `iframe[srcdoc]` recursion depth.
    srcdoc_depth: u8,
}

impl<'a> HtmlRewriteState<'a> {
    /// Initialize HTML rewriting state for one document pass.
    fn new(
        gateway_prefix: &'a GatewayPrefix,
        document_url: Url,
        bootstrap_script: Option<&'a str>,
        output_limit: usize,
        srcdoc_depth: u8,
    ) -> Self {
        Self {
            gateway_prefix,
            current_base: RefCell::new(document_url),
            base_href_seen: Cell::new(false),
            bootstrap_script,
            output_limit,
            srcdoc_depth,
        }
    }

    /// Resolve and encode `value` against the current document base URL within `output_limit`.
    fn rewrite_url(&self, value: &str) -> Result<Option<String>> {
        let base = self.current_base.borrow();
        self.gateway_prefix
            .rewrite_url_value(&base, value)?
            .map(|rewritten| bounded_value(rewritten, self.output_limit))
            .transpose()
    }

    /// Resolve a `<base href>` attribute, updating `current_base` on the first occurrence.
    fn rewrite_base_href(&self, value: &str) -> Result<Option<String>> {
        let base = self.current_base.borrow().clone();
        let Some(target) = self.gateway_prefix.resolve_url_value(&base, value)? else {
            return Ok(None);
        };
        if !self.base_href_seen.get() {
            self.current_base.replace(target.clone());
            self.base_href_seen.set(true);
        }
        bounded_value(self.gateway_prefix.encode(&target), self.output_limit).map(Some)
    }

    /// Rewrite inline CSS or `<style>` text against the current document base URL.
    fn rewrite_css(&self, css: &str) -> Result<String> {
        let base = self.current_base.borrow().clone();
        RewriteContext::new(self.gateway_prefix.clone(), base)
            .rewrite_css_with_limit(css, self.output_limit)
    }

    /// Recursively rewrite an `iframe[srcdoc]` HTML payload while enforcing `MAX_SRCDOC_NESTING_DEPTH`.
    fn rewrite_srcdoc(&self, html: &str) -> Result<String> {
        if self.srcdoc_depth >= MAX_SRCDOC_NESTING_DEPTH {
            return Err(WebviewError::SrcdocNestingLimit {
                max_depth: MAX_SRCDOC_NESTING_DEPTH,
            });
        }
        let base = self.current_base.borrow().clone();
        let mut context = RewriteContext::new(self.gateway_prefix.clone(), base);
        context.srcdoc_depth = self.srcdoc_depth + 1;
        if let Some(script) = self.bootstrap_script {
            context = context.with_bootstrap_script(script);
        }
        context.rewrite_html_with_limit(html, self.output_limit)
    }

    /// Rewrite a `<meta http-equiv="refresh">` content attribute against the current base URL.
    fn rewrite_refresh(&self, value: &str) -> Result<String> {
        let base = self.current_base.borrow();
        rewrite_refresh_value_with_limit(value, &base, self.gateway_prefix, self.output_limit)
    }
}

/// Rewrite URL-bearing, `srcset`, `srcdoc`, `style`, and `<meta refresh>` attributes on `element`.
fn rewrite_html_element<H>(
    element: &mut Element<'_, '_, H>,
    state: &HtmlRewriteState<'_>,
) -> std::result::Result<(), Box<dyn Error + Send + Sync>>
where
    H: HandlerTypes,
{
    let tag_name = element.tag_name();
    let local_tag = xml_local_name(tag_name.as_str());
    let is_base = local_tag.eq_ignore_ascii_case("base");
    // lol_html intentionally exposes the source spelling, including character references. HTML
    // semantics resolve those references before URL parsing, so decode exactly once at this
    // adapter boundary and keep the downstream URL/CSS/srcdoc transforms over semantic values.
    let attributes: Vec<(String, String)> = element
        .attributes()
        .iter()
        .map(|attribute| {
            let value = attribute.value();
            (
                attribute.name(),
                html_escape::decode_html_entities(&value).into_owned(),
            )
        })
        .collect();
    let is_meta_refresh = local_tag.eq_ignore_ascii_case("meta")
        && attributes.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("http-equiv") && value.trim().eq_ignore_ascii_case("refresh")
        });
    for (name, value) in attributes {
        let lower_name = name.to_ascii_lowercase();
        if is_base && lower_name == "href" {
            if let Some(rewritten) = state.rewrite_base_href(value.as_str())? {
                element.set_attribute(name.as_str(), rewritten.as_str())?;
            }
        } else if lower_name == "srcdoc" {
            let rewritten = state.rewrite_srcdoc(value.as_str())?;
            element.set_attribute(name.as_str(), rewritten.as_str())?;
        } else if lower_name == "ping" {
            let rewritten = rewrite_url_list_value(value.as_str(), state)?;
            element.set_attribute(name.as_str(), rewritten.as_str())?;
        } else if is_meta_refresh && lower_name == "content" {
            let rewritten = state.rewrite_refresh(value.as_str())?;
            element.set_attribute(name.as_str(), rewritten.as_str())?;
        } else if is_url_attribute(lower_name.as_str()) {
            if let Some(rewritten) = state.rewrite_url(value.as_str())? {
                element.set_attribute(name.as_str(), rewritten.as_str())?;
            }
        } else if is_srcset_attribute(lower_name.as_str()) {
            let rewritten = rewrite_srcset_value(value.as_str(), state)?;
            element.set_attribute(name.as_str(), rewritten.as_str())?;
        } else if lower_name == "style" {
            let rewritten = state.rewrite_css(value.as_str())?;
            element.set_attribute(name.as_str(), rewritten.as_str())?;
        }
    }
    Ok(())
}

/// Buffer `<style>` text chunks and emit rewritten CSS on the final chunk of the text node.
fn rewrite_style_text(
    text: &mut TextChunk<'_>,
    state: &HtmlRewriteState<'_>,
    buffer: &RefCell<String>,
) -> std::result::Result<(), Box<dyn Error + Send + Sync>> {
    let mut buffered = buffer.borrow_mut();
    buffered.push_str(text.as_str());
    if !text.last_in_text_node() {
        text.replace("", ContentType::Text);
        return Ok(());
    }

    let css = std::mem::take(&mut *buffered);
    drop(buffered);
    let rewritten = state.rewrite_css(css.as_str())?;
    text.replace(rewritten.as_str(), ContentType::Text);
    Ok(())
}

/// Return the local part of an XML-qualified element or attribute name (after any `prefix:`).
fn xml_local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// Return whether an SVG element tag must be stripped because it can execute scripts or embed content.
fn is_forbidden_svg_tag(tag: &str) -> bool {
    let local = xml_local_name(tag);
    local.eq_ignore_ascii_case("script")
        || local.eq_ignore_ascii_case("foreignobject")
        || local.eq_ignore_ascii_case("iframe")
        || local.eq_ignore_ascii_case("embed")
        || local.eq_ignore_ascii_case("object")
        || local.eq_ignore_ascii_case("animate")
        || local.eq_ignore_ascii_case("set")
        || local.eq_ignore_ascii_case("animatemotion")
        || local.eq_ignore_ascii_case("animatetransform")
}

/// Strip ASCII control characters (`<= 0x20`) and tabs/newlines per WHATWG URL preprocessing,
/// returning whether the resulting scheme is a forbidden active script scheme.
fn has_forbidden_svg_href_scheme(value: &str) -> bool {
    let normalized: String = value
        .chars()
        .filter(|ch| (*ch as u32) > 0x20)
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    normalized.starts_with("javascript:") || normalized.starts_with("vbscript:")
}

/// Strip `on*` event handlers and `javascript:` links from an SVG element.
fn sanitize_svg_element_attributes<H>(
    element: &mut Element<'_, '_, H>,
) -> std::result::Result<(), Box<dyn Error + Send + Sync>>
where H: HandlerTypes {
    let attrs: Vec<(String, String)> = element
        .attributes()
        .iter()
        .map(|attr| {
            (
                attr.name(),
                html_escape::decode_html_entities(&attr.value()).into_owned(),
            )
        })
        .collect();
    for (name, value) in attrs {
        let lower = name.to_ascii_lowercase();
        let local = xml_local_name(lower.as_str());
        if lower.starts_with("on") || local.starts_with("on") {
            element.remove_attribute(name.as_str());
            continue;
        }
        if local == "href" && has_forbidden_svg_href_scheme(value.as_str()) {
            element.remove_attribute(name.as_str());
        }
    }
    Ok(())
}

/// Return whether lowercased attribute `name` holds a single URL value.
fn is_url_attribute(name: &str) -> bool {
    xml_local_name(name) == "href"
        || matches!(
            name,
            "src" | "action" | "poster" | "data" | "cite" | "formaction" | "manifest"
        )
}

/// Return whether lowercased attribute `name` holds a `srcset` candidate list.
fn is_srcset_attribute(name: &str) -> bool {
    matches!(name, "srcset" | "imagesrcset")
}

/// Rewrite every candidate URL in a `srcset` or `imagesrcset` attribute value.
fn rewrite_srcset_value(value: &str, state: &HtmlRewriteState<'_>) -> Result<String> {
    let mut out = BoundedString::new(value.len(), state.output_limit);
    let mut first = true;
    visit_srcset_candidates(value, |SrcsetCandidate { url, descriptor }| {
        let rewritten = state.rewrite_url(&url)?.unwrap_or(url);
        if !first {
            out.push_str(", ")?;
        }
        first = false;
        out.push_str(&rewritten)?;
        if !descriptor.is_empty() {
            out.push(' ')?;
            out.push_str(&descriptor)?;
        }
        Ok(())
    })?;
    Ok(out.finish())
}

/// Rewrite a space-separated HTML URL list, such as an anchor `ping` value.
fn rewrite_url_list_value(value: &str, state: &HtmlRewriteState<'_>) -> Result<String> {
    let mut rewritten = BoundedString::new(value.len(), state.output_limit);
    let mut first = true;
    for candidate in value.split_whitespace() {
        if !first {
            rewritten.push(' ')?;
        }
        first = false;
        let candidate = state
            .rewrite_url(candidate)?
            .unwrap_or_else(|| candidate.to_string());
        rewritten.push_str(&candidate)?;
    }
    Ok(rewritten.finish())
}

/// Skip a CSS `/* ... */` comment starting at `start`, returning the byte offset immediately
/// after `*/` (or `bytes.len()` if unterminated), or `None` if `start` does not begin a comment.
fn skip_css_comment(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'/') || bytes.get(start + 1) != Some(&b'*') {
        return None;
    }
    let mut i = start + 2;
    while i < bytes.len() {
        if bytes.get(i) == Some(&b'*') && bytes.get(i + 1) == Some(&b'/') {
            return Some(i + 2);
        }
        i += 1;
    }
    Some(bytes.len())
}

/// Scan from `open_quote` (an opening `'` or `"`) to the byte index of its matching unescaped
/// closing quote, returning `None` if the string is unterminated or broken by a CSS newline.
fn find_css_string_close(bytes: &[u8], open_quote: usize) -> Option<usize> {
    let quote = *bytes.get(open_quote)?;
    let mut i = open_quote + 1;
    let mut escaped = false;
    while i < bytes.len() {
        let b = *bytes.get(i)?;
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == quote {
            return Some(i);
        } else if matches!(b, b'\n' | b'\r' | 0x0c) {
            // Unescaped newlines terminate CSS string tokens (CSS Syntax Level 3 §4.3.4).
            return None;
        }
        i += 1;
    }
    None
}

/// Consume a CSS hex escape (`\XXXXXX` plus one optional trailing whitespace or CRLF) starting at
/// the first hex digit `hex_start`, returning `(decoded_char, next_pos)`.
fn decode_css_hex_escape(bytes: &[u8], hex_start: usize) -> Option<(char, usize)> {
    let mut value: u32 = 0;
    let mut cursor = hex_start;
    // CSS Syntax Level 3 §4.3.7 allows at most 6 hexadecimal digits per escape.
    let max_end = hex_start.saturating_add(6).min(bytes.len());
    while cursor < max_end {
        let Some(&b) = bytes.get(cursor) else {
            break;
        };
        let Some(digit) = char::from(b).to_digit(16) else {
            break;
        };
        value = value.saturating_mul(16).saturating_add(digit);
        cursor += 1;
    }
    if bytes.get(cursor) == Some(&b'\r') && bytes.get(cursor + 1) == Some(&b'\n') {
        cursor += 2;
    } else if bytes
        .get(cursor)
        .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c))
    {
        cursor += 1;
    }
    Some((char::from_u32(value)?, cursor))
}

/// Decode one CSS Syntax Level 3 identifier character (raw byte or backslash escape) at `pos`,
/// returning `(decoded_char, next_pos)`.
fn decode_css_ident_char(bytes: &[u8], pos: usize) -> Option<(char, usize)> {
    let first = *bytes.get(pos)?;
    if first != b'\\' {
        return Some((char::from(first), pos + 1));
    }
    let next = *bytes.get(pos + 1)?;
    if matches!(next, b'\n' | b'\r' | 0x0c) {
        return None;
    }
    if next.is_ascii_hexdigit() {
        return decode_css_hex_escape(bytes, pos + 1);
    }
    Some((char::from(next), pos + 2))
}

/// Match an ASCII case-insensitive CSS identifier (allowing CSS backslash escapes) at `start`,
/// returning the byte offset immediately after the matched identifier.
fn match_css_ident_at(bytes: &[u8], start: usize, target: &[u8]) -> Option<usize> {
    let mut cursor = start;
    for &expected in target {
        let (decoded, next) = decode_css_ident_char(bytes, cursor)?;
        if !decoded.is_ascii() || !(decoded as u8).eq_ignore_ascii_case(&expected) {
            return None;
        }
        cursor = next;
    }
    Some(cursor)
}

/// Match a CSS function call `<ident>(` (allowing backslash escapes in `<ident>`) at `start`,
/// returning the byte offset immediately after `(`.
fn match_css_function_at(bytes: &[u8], start: usize, names: &[&[u8]]) -> Option<usize> {
    for name in names {
        if let Some(after_ident) = match_css_ident_at(bytes, start, name) {
            if bytes.get(after_ident) == Some(&b'(') {
                return Some(after_ident + 1);
            }
        }
    }
    None
}

/// Match a CSS `@import` at-rule (allowing backslash escapes in `import`) at `start`,
/// returning the byte offset immediately after the rule name.
fn match_css_at_import_at(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'@') {
        return None;
    }
    let end = match_css_ident_at(bytes, start + 1, b"import")?;
    // Ensure the rule name is not a prefix of a longer identifier (e.g. `@important`).
    if bytes
        .get(end)
        .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'\\'))
    {
        return None;
    }
    Some(end)
}

/// Skip any interleaved ASCII whitespace and `/* ... */` CSS comments at the start of `input`.
fn skip_css_ws_and_comments(input: &str) -> usize {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        } else if let Some(after_comment) = skip_css_comment(bytes, i) {
            i = after_comment;
        } else {
            break;
        }
    }
    i
}

/// Find the first CSS token matched by `matcher` outside CSS comments, strings, and unquoted
/// `url(...)` values. Returns `(match_start, match_end)`.
fn find_css_token_outside_comments(
    input: &str,
    matcher: impl Fn(&[u8], usize) -> Option<usize>,
) -> Option<(usize, usize)> {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut in_unquoted_url = false;
    while i < bytes.len() {
        let b = bytes.get(i).copied()?;
        if in_unquoted_url {
            if b == b'\\' {
                // Skip escaped character inside unquoted url(...) (e.g. `\)`).
                i = i.saturating_add(2);
                continue;
            }
            if b == b')' {
                in_unquoted_url = false;
            }
            i += 1;
            continue;
        }
        if let Some(after_comment) = skip_css_comment(bytes, i) {
            i = after_comment;
            continue;
        }
        if let Some(end) = matcher(bytes, i) {
            return Some((i, end));
        }
        // Unquoted `url(...)` arguments may contain `/*` sequences (e.g. `https://example.com/*/a`)
        // that are URL path characters rather than CSS comments; track unquoted mode explicitly.
        if let Some(after_url) = match_css_function_at(bytes, i, &[b"url"]) {
            i = after_url;
            while i < bytes.len() && bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
                i += 1;
            }
            if let Some(&next_b) = bytes.get(i) {
                if matches!(next_b, b'\'' | b'"') {
                    i = find_css_string_close(bytes, i).map_or(bytes.len(), |end| end + 1);
                } else if next_b != b')' {
                    in_unquoted_url = true;
                }
            }
            continue;
        }
        if matches!(b, b'\'' | b'"') {
            i = find_css_string_close(bytes, i).map_or(bytes.len(), |end| end + 1);
            continue;
        }
        i = if b == b'\\' {
            i.saturating_add(2)
        } else {
            i + 1
        };
    }
    None
}

/// Rewrite all CSS `url(...)` references (including CSS-escaped `u\72 l(...)`) in `input` within
/// output byte budget `limit`.
fn rewrite_css_urls(input: &str, ctx: &RewriteContext, limit: usize) -> Result<String> {
    let mut output = BoundedString::new(input.len(), limit);
    let mut rest = input;
    while let Some((index, open_end)) = find_css_token_outside_comments(rest, |bytes, pos| {
        match_css_function_at(bytes, pos, &[b"url"])
    }) {
        let (before, after_url) = split_at_checked(rest, index)?;
        let (url_token, after_open) = split_at_checked(after_url, open_end - index)?;
        output.push_str(before)?;
        output.push_str(url_token)?;
        let close_index = match find_css_url_end(after_open) {
            CssUrlEnd::Close(index) => index,
            CssUrlEnd::Nested(index) => {
                let (malformed, nested) = split_at_checked(after_open, index)?;
                output.push_str(malformed)?;
                rest = nested;
                continue;
            }
            CssUrlEnd::Missing => {
                output.push_str(after_open)?;
                return Ok(output.finish());
            }
        };
        let (raw_value, close_and_tail) = split_at_checked(after_open, close_index)?;
        let (_, tail) = split_at_checked(close_and_tail, ')'.len_utf8())?;
        let (quote, value) = trim_css_url(raw_value);
        if let Some(rewritten) = ctx.rewrite_url(value)? {
            if let Some(quote) = quote {
                output.push(quote)?;
                output.push_str(rewritten.as_str())?;
                output.push(quote)?;
            } else {
                output.push_str(rewritten.as_str())?;
            }
        } else {
            output.push_str(raw_value)?;
        }
        output.push(')')?;
        rest = tail;
    }
    output.push_str(rest)?;
    Ok(output.finish())
}

/// Locate the closing `)` of a balanced CSS function argument list starting immediately after `(`.
fn find_balanced_css_paren_end(input: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut depth = 1usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes.get(i).copied()?;
        if let Some(after_comment) = skip_css_comment(bytes, i) {
            i = after_comment;
            continue;
        }
        if matches!(b, b'\'' | b'"') {
            i = find_css_string_close(bytes, i).map_or(bytes.len(), |end| end + 1);
            continue;
        }
        if b == b'\\' {
            i = i.saturating_add(2);
            continue;
        }
        if b == b'(' {
            depth += 1;
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Emit `raw_url` wrapped in `quote_char`, rewriting it through `ctx` when applicable.
fn emit_rewritten_quoted_url(
    raw_url: &str,
    quote_char: char,
    ctx: &RewriteContext,
    output: &mut BoundedString,
) -> Result<()> {
    output.push(quote_char)?;
    if let Some(rewritten) = ctx.rewrite_url(raw_url)? {
        output.push_str(rewritten.as_str())?;
    } else {
        output.push_str(raw_url)?;
    }
    output.push(quote_char)
}

/// Rewrite bare quoted image URLs inside `image-set(...)` and `-webkit-image-set(...)` calls.
/// Nested `url(...)` arguments are left untouched for [`rewrite_css_urls`].
fn rewrite_css_image_sets(input: &str, ctx: &RewriteContext, limit: usize) -> Result<String> {
    let mut output = BoundedString::new(input.len(), limit);
    let mut rest = input;
    while let Some((index, open_end)) = find_css_token_outside_comments(rest, |bytes, pos| {
        match_css_function_at(bytes, pos, &[b"image-set", b"-webkit-image-set"])
    }) {
        let (before, after_fn) = split_at_checked(rest, index)?;
        let (fn_token, after_open) = split_at_checked(after_fn, open_end - index)?;
        output.push_str(before)?;
        output.push_str(fn_token)?;
        let Some(close_index) = find_balanced_css_paren_end(after_open) else {
            output.push_str(after_open)?;
            return Ok(output.finish());
        };
        let (args, close_and_tail) = split_at_checked(after_open, close_index)?;
        let (_, tail) = split_at_checked(close_and_tail, ')'.len_utf8())?;
        rewrite_image_set_args(args, ctx, &mut output)?;
        output.push(')')?;
        rest = tail;
    }
    output.push_str(rest)?;
    Ok(output.finish())
}

/// Rewrite top-level quoted URL strings inside an `image-set(...)` argument list while skipping
/// nested function calls such as `url(...)` or `type("image/webp")`.
fn rewrite_image_set_args(
    args: &str,
    ctx: &RewriteContext,
    output: &mut BoundedString,
) -> Result<()> {
    let bytes = args.as_bytes();
    let mut i = 0usize;
    let mut paren_depth = 0usize;
    let mut segment_start = 0usize;
    while i < bytes.len() {
        let Some(&b) = bytes.get(i) else {
            break;
        };
        if let Some(after_comment) = skip_css_comment(bytes, i) {
            i = after_comment;
            continue;
        }
        if b == b'(' {
            paren_depth += 1;
            i += 1;
            continue;
        }
        if b == b')' {
            paren_depth = paren_depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if matches!(b, b'\'' | b'"') {
            let Some(close) = find_css_string_close(bytes, i) else {
                break;
            };
            // Only top-level string literals (`paren_depth == 0`) are image-set URLs; nested
            // strings such as `type("image/png")` or `url("...")` belong to inner functions.
            if paren_depth == 0 {
                let prefix = args
                    .get(segment_start..i)
                    .ok_or_else(|| WebviewError::Render("invalid UTF-8 boundary in CSS".into()))?;
                let raw_url = args
                    .get((i + 1)..close)
                    .ok_or_else(|| WebviewError::Render("invalid UTF-8 boundary in CSS".into()))?;
                output.push_str(prefix)?;
                emit_rewritten_quoted_url(raw_url, char::from(b), ctx, output)?;
                segment_start = close + 1;
            }
            i = close + 1;
            continue;
        }
        i += 1;
    }
    if let Some(tail) = args.get(segment_start..) {
        output.push_str(tail)?;
    }
    Ok(())
}

/// Termination outcome when scanning inside a CSS `url(...)` argument.
enum CssUrlEnd {
    /// Byte offset of the matching closing parenthesis `)`.
    Close(usize),
    /// Byte offset of a nested `url(` encountered before any closing parenthesis.
    Nested(usize),
    /// Input ended before a closing parenthesis was found.
    Missing,
}

/// Locate the closing parenthesis or nested `url(` after an opening `url(` token.
fn find_css_url_end(input: &str) -> CssUrlEnd {
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in input.char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if quote.is_some_and(|expected| expected == character) {
            quote = None;
        } else if quote.is_none() && matches!(character, '\'' | '"') {
            quote = Some(character);
        } else if quote.is_none() && character == ')' {
            return CssUrlEnd::Close(index);
        } else if quote.is_none()
            && index > 0
            && input.get(index..).is_some_and(|tail| {
                tail.get(..4)
                    .is_some_and(|token| token.eq_ignore_ascii_case("url("))
            })
        {
            return CssUrlEnd::Nested(index);
        }
    }
    CssUrlEnd::Missing
}

/// Trim whitespace and extract any matching outer quote character from a CSS `url(...)` argument.
fn trim_css_url(raw_value: &str) -> (Option<char>, &str) {
    let trimmed = raw_value.trim();
    if let Some(value) = trimmed
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
    {
        (Some('"'), value)
    } else if let Some(value) = trimmed
        .strip_prefix('\'')
        .and_then(|value| value.strip_suffix('\''))
    {
        (Some('\''), value)
    } else {
        (None, trimmed)
    }
}

/// Rewrite string-form CSS `@import "..."` rules (including hex-escaped `@import` and
/// intervening comments) in `input` within output byte budget `limit`.
fn rewrite_css_imports(input: &str, ctx: &RewriteContext, limit: usize) -> Result<String> {
    let mut output = BoundedString::new(input.len(), limit);
    let mut rest = input;
    while let Some((index, token_end)) =
        find_css_token_outside_comments(rest, match_css_at_import_at)
    {
        let (before, after_import) = split_at_checked(rest, index)?;
        let (import_token, after_token) = split_at_checked(after_import, token_end - index)?;
        output.push_str(before)?;
        output.push_str(import_token)?;
        let trivia_len = skip_css_ws_and_comments(after_token);
        let (trivia, after_trivia) = split_at_checked(after_token, trivia_len)?;
        output.push_str(trivia)?;
        let Some(quote) = after_trivia
            .chars()
            .next()
            .filter(|ch| matches!(ch, '"' | '\''))
        else {
            rest = after_trivia;
            continue;
        };
        let Some(after_quote) = after_trivia.strip_prefix(quote) else {
            output.push_str(after_trivia)?;
            return Ok(output.finish());
        };
        let Some((value, tail)) = after_quote.split_once(quote) else {
            output.push(quote)?;
            output.push_str(after_quote)?;
            return Ok(output.finish());
        };
        output.push(quote)?;
        if let Some(rewritten) = ctx.rewrite_url(value)? {
            output.push_str(rewritten.as_str())?;
        } else {
            output.push_str(value)?;
        }
        output.push(quote)?;
        rest = tail;
    }
    output.push_str(rest)?;
    Ok(output.finish())
}

/// Rewrite a Refresh header or meta refresh content value through the gateway.
pub(crate) fn rewrite_refresh_value(
    value: &str,
    base_url: &Url,
    gateway_prefix: &GatewayPrefix,
) -> Result<String> {
    rewrite_refresh_value_with_limit(value, base_url, gateway_prefix, usize::MAX)
}

/// Rewrite a Refresh header or `<meta http-equiv="refresh">` value within byte budget `limit`.
fn rewrite_refresh_value_with_limit(
    value: &str,
    base_url: &Url,
    gateway_prefix: &GatewayPrefix,
    limit: usize,
) -> Result<String> {
    let Some(url_index) = find_refresh_url_key(value) else {
        return Ok(value.to_string());
    };
    let (before_url, after_url) = split_at_checked(value, url_index)?;
    let (url_token, after_token) = split_at_checked(after_url, "url".len())?;
    let whitespace_len = after_token
        .bytes()
        .take_while(u8::is_ascii_whitespace)
        .count();
    let (whitespace, after_whitespace) = split_at_checked(after_token, whitespace_len)?;
    let Some(after_equals) = after_whitespace.strip_prefix('=') else {
        return Ok(value.to_string());
    };
    let value_whitespace_len = after_equals
        .bytes()
        .take_while(u8::is_ascii_whitespace)
        .count();
    let (value_whitespace, raw_target) = split_at_checked(after_equals, value_whitespace_len)?;
    let (quote, target, suffix) = split_refresh_target(raw_target);
    let Some(rewritten) = gateway_prefix.rewrite_url_value(base_url, target)? else {
        return Ok(value.to_string());
    };

    let mut output = BoundedString::new(value.len(), limit);
    output.push_str(before_url)?;
    output.push_str(url_token)?;
    output.push_str(whitespace)?;
    output.push('=')?;
    output.push_str(value_whitespace)?;
    if let Some(quote) = quote {
        output.push(quote)?;
        output.push_str(rewritten.as_str())?;
        output.push(quote)?;
    } else {
        output.push_str(rewritten.as_str())?;
    }
    output.push_str(suffix)?;
    Ok(output.finish())
}

/// Find the byte offset of the `url=` parameter key in a Refresh value, case-insensitively.
fn find_refresh_url_key(value: &str) -> Option<usize> {
    let mut rest = value;
    let mut offset = 0_usize;
    while let Some(index) = find_ascii_case_insensitive(rest, "url") {
        let absolute_index = offset.checked_add(index)?;
        let after_url = rest.get(index.checked_add("url".len())?..)?;
        let whitespace_len = after_url
            .bytes()
            .take_while(u8::is_ascii_whitespace)
            .count();
        if after_url
            .get(whitespace_len..)
            .is_some_and(|tail| tail.starts_with('='))
        {
            return Some(absolute_index);
        }
        let advance = index.checked_add("url".len())?;
        rest = rest.get(advance..)?;
        offset = offset.checked_add(advance)?;
    }
    None
}

/// Split a Refresh URL target into its optional quote delimiter, target URL slice, and trailing suffix.
fn split_refresh_target(raw_target: &str) -> (Option<char>, &str, &str) {
    if let Some(quote) = raw_target
        .chars()
        .next()
        .filter(|ch| matches!(ch, '"' | '\''))
    {
        if let Some(after_quote) = raw_target.strip_prefix(quote) {
            if let Some((target, suffix)) = after_quote.split_once(quote) {
                return (Some(quote), target, suffix);
            }
            return (Some(quote), after_quote, "");
        }
    }

    let target = raw_target.trim_end();
    let suffix = raw_target.get(target.len()..).unwrap_or_default();
    (None, target, suffix)
}

/// Find the first ASCII case-insensitive byte offset of `pattern` in `input`.
fn find_ascii_case_insensitive(input: &str, pattern: &str) -> Option<usize> {
    let pattern = pattern.as_bytes();
    (!pattern.is_empty()).then_some(())?;
    input
        .as_bytes()
        .windows(pattern.len())
        .position(|candidate| candidate.eq_ignore_ascii_case(pattern))
}

/// Split `input` at byte `index`, returning a render error if `index` is not a UTF-8 boundary.
fn split_at_checked(input: &str, index: usize) -> Result<(&str, &str)> {
    let Some(before) = input.get(..index) else {
        return Err(WebviewError::Render(format!(
            "invalid UTF-8 split boundary {index}"
        )));
    };
    let Some(after) = input.get(index..) else {
        return Err(WebviewError::Render(format!(
            "invalid UTF-8 split boundary {index}"
        )));
    };
    Ok((before, after))
}

/// Format an inline `<script>` tag for the bootstrap runtime in HTML or XHTML syntax.
fn bootstrap_tag(script: &str, serialization: BootstrapSerialization) -> String {
    let source = match serialization {
        BootstrapSerialization::Html => script.to_string(),
        BootstrapSerialization::Xhtml => {
            let escaped = script.replace("]]>", "]]]]><![CDATA[>");
            format!("<![CDATA[\n{escaped}\n]]>")
        }
    };
    format!("<script data-rings-webview-bootstrap>{source}</script>")
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::url::GatewayPrefix;
    use crate::url::TargetUrl;

    fn context() -> Result<RewriteContext> {
        Ok(RewriteContext::new(
            GatewayPrefix::new("/webview/")?,
            TargetUrl::parse("https://example.com/app/page.html")?.into_url(),
        ))
    }

    #[test]
    fn test_html_rewrites_relative_subresources_and_srcset() -> Result<()> {
        let ctx = context()?;
        let html = r#"<a href="next.html"><img src="/img.png" srcset="small.png 1x, /big.png 2x"><form action='../submit'></form></a>"#;

        let rewritten = ctx.rewrite_html(html)?;

        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Fnext%2Ehtml"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fimg%2Epng"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fsubmit"));
        assert!(rewritten.contains("1x"));
        assert!(rewritten.contains("2x"));
        Ok(())
    }

    #[test]
    fn test_html_decodes_character_references_before_url_rewrite() -> Result<()> {
        let rewritten = context()?
            .rewrite_html(r#"<a href="/search?q=test&amp;gbv=1&amp;page=&#x32;">results</a>"#)?;

        assert!(
            rewritten.contains(
                "/webview/https%3A%2F%2Fexample%2Ecom%2Fsearch%3Fq%3Dtest%26gbv%3D1%26page%3D2"
            ),
            "{rewritten}",
        );
        assert_absent(&rewritten, "%26amp%3B");
        Ok(())
    }

    #[test]
    fn test_html_srcset_tokenizer_preserves_data_url_and_candidate_boundaries() -> Result<()> {
        let ctx = context()?;
        let html = r#"<img srcset="data:image/svg+xml,%3Csvg%3E,%3C/svg%3E, /next.png 2x"><img srcset="first.png 1x,,, /last.png 2x">"#;

        let rewritten = ctx.rewrite_html(html)?;

        assert!(rewritten.contains("data:image/svg+xml,%3Csvg%3E,%3C/svg%3E"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fnext%2Epng 2x"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Ffirst%2Epng 1x"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Flast%2Epng 2x"));
        Ok(())
    }

    #[derive(Deserialize)]
    struct SrcsetContractCase {
        name: String,
        input: String,
        rust_output: String,
        candidates: Vec<SrcsetContractCandidate>,
    }

    #[derive(Deserialize)]
    struct SrcsetContractCandidate {
        url: String,
        descriptor: String,
    }

    #[test]
    fn test_html_srcset_tokenizer_obeys_shared_runtime_contract() -> Result<()> {
        let cases: Vec<SrcsetContractCase> =
            serde_json::from_str(include_str!("srcset_contract.json")).map_err(|error| {
                WebviewError::transport(format!("invalid shared srcset contract: {error}"))
            })?;
        for case in cases {
            let mut actual = Vec::new();
            visit_srcset_candidates(&case.input, |candidate| {
                actual.push(candidate);
                Ok(())
            })?;
            let expected = case
                .candidates
                .into_iter()
                .map(|candidate| SrcsetCandidate {
                    url: candidate.url,
                    descriptor: candidate.descriptor,
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "{}", case.name);
            let html = format!(r#"<img srcset='{}'>"#, case.input);
            let rewritten = context()?.rewrite_html(html.as_str())?;
            assert_eq!(
                rewritten,
                format!(r#"<img srcset="{}">"#, case.rust_output),
                "{} rewrite output",
                case.name
            );
        }
        Ok(())
    }

    #[test]
    fn test_css_rewrites_urls_and_imports() -> Result<()> {
        let ctx = context()?;
        let css = r#"@import "theme/base.css"; body { background: url('/assets/bg.png'); }"#;

        let rewritten = ctx.rewrite_css(css)?;

        assert!(
            rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Ftheme%2Fbase%2Ecss")
        );
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fassets%2Fbg%2Epng"));
        Ok(())
    }

    #[test]
    fn test_bounded_rewriters_preserve_typed_overflow_for_css_and_html_attributes() -> Result<()> {
        let ctx = context()?;
        for result in [
            ctx.rewrite_css_with_limit("a { background: url('/large.png'); }", 16),
            ctx.rewrite_html_with_limit("<img srcset='/one.png 1x, /two.png 2x'>", 24),
        ] {
            assert!(matches!(
                result,
                Err(WebviewError::Transport(
                    crate::error::TransportFailure::ResponseBodyTooLarge { .. }
                ))
            ));
        }
        Ok(())
    }

    #[test]
    fn test_bootstrap_injects_before_page_scripts() -> Result<()> {
        let ctx = context()?.with_bootstrap_script("globalThis.__ringsWebview = true;");

        let rewritten = ctx.rewrite_html("<html><script src=\"app.js\"></script></html>")?;

        assert!(rewritten.contains("data-rings-webview-bootstrap"));
        assert!(rewritten.contains("__ringsWebview"));
        Ok(())
    }

    #[test]
    fn test_html_rewrites_case_whitespace_unquoted_and_inline_style_urls() -> Result<()> {
        let ctx = context()?;
        let html = r#"<A HREF = next.html><img SRC=/img.png SRCSET='small.png 1x, /big.png 2x'><button formaction=../submit></button><div STYLE="background: URL(bg.png)"></div></A>"#;

        let rewritten = ctx.rewrite_html(html)?;

        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Fnext%2Ehtml"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fimg%2Epng"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fsubmit"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Fbg%2Epng"));
        Ok(())
    }

    #[test]
    fn test_html_rewrites_style_element_urls() -> Result<()> {
        let ctx = context()?;
        let html = r#"<style>@import "theme/base.css"; body { background: url("/assets/bg.png"); }</style>"#;

        let rewritten = ctx.rewrite_html(html)?;

        assert!(
            rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Ftheme%2Fbase%2Ecss")
        );
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fassets%2Fbg%2Epng"));
        assert_absent(&rewritten, "@import \"theme/base.css\"");
        assert_absent(&rewritten, "url(\"/assets/bg.png\")");
        Ok(())
    }

    #[test]
    fn test_html_rewrites_anchor_ping_url_lists() -> Result<()> {
        let ctx = context()?;
        let html =
            r#"<a href="next.html" ping="ping/one https://metrics.example/ping/two">next</a>"#;

        let rewritten = ctx.rewrite_html(html)?;

        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Fping%2Fone"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fmetrics%2Eexample%2Fping%2Ftwo"));
        assert_absent(&rewritten, "ping/one https://metrics.example/ping/two");
        Ok(())
    }

    #[test]
    fn test_html_rewrites_srcdoc_document_urls() -> Result<()> {
        let ctx = context()?.with_bootstrap_script("globalThis.__ringsWebview = true;");
        let html = r#"<iframe srcdoc="<img src=&quot;https://example.test/x.png&quot;><a href=&quot;next.html&quot;>next</a>"></iframe>"#;

        let rewritten = ctx.rewrite_html(html)?;

        assert!(
            rewritten.contains("/webview/https%3A%2F%2Fexample%2Etest%2Fx%2Epng"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Fnext%2Ehtml"),
            "{rewritten}"
        );
        assert!(rewritten.contains("data-rings-webview-bootstrap"));
        assert_absent(&rewritten, "https://example.test/x.png");
        assert_absent(&rewritten, "href=\"next.html\"");
        Ok(())
    }

    #[test]
    fn test_html_rejects_srcdoc_nesting_beyond_the_explicit_bound() -> Result<()> {
        let ctx = context()?;
        let mut html = "<p>leaf</p>".to_string();
        for _ in 0..=MAX_SRCDOC_NESTING_DEPTH {
            let escaped = html.replace('&', "&amp;").replace('"', "&quot;");
            html = format!(r#"<iframe srcdoc="{escaped}"></iframe>"#);
        }

        assert!(matches!(
            ctx.rewrite_html(&html),
            Err(WebviewError::SrcdocNestingLimit {
                max_depth: MAX_SRCDOC_NESTING_DEPTH
            })
        ));
        Ok(())
    }

    #[test]
    fn test_html_rewrites_meta_refresh_urls() -> Result<()> {
        let ctx = context()?;
        let html = r#"<meta http-equiv="refresh" content="0; URL = '../login?next=1'">"#;

        let rewritten = ctx.rewrite_html(html)?;

        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Flogin%3Fnext%3D1"));
        assert_absent(&rewritten, "../login?next=1");
        Ok(())
    }

    #[test]
    fn test_html_base_href_controls_following_relative_rewrites() -> Result<()> {
        let ctx = context()?;
        let html = r#"<html><head><base href="/assets/"><link href="site.css"><style>.hero { background: url(hero.png); }</style></head><body><img src="photo.png"><script src="app.js"></script></body></html>"#;

        let rewritten = ctx.rewrite_html(html)?;

        for expected in [
            "https://example.com/assets/",
            "https://example.com/assets/site.css",
            "https://example.com/assets/hero.png",
            "https://example.com/assets/photo.png",
            "https://example.com/assets/app.js",
        ] {
            assert!(rewritten.contains(
                GatewayPrefix::new("/webview/")?
                    .encode(&Url::parse(expected)?)
                    .as_str()
            ));
        }
        assert_absent(&rewritten, "href=\"site.css\"");
        assert_absent(&rewritten, "url(hero.png)");
        assert_absent(&rewritten, "src=\"photo.png\"");
        Ok(())
    }

    #[test]
    fn test_css_rewrites_case_whitespace_and_import_url_forms() -> Result<()> {
        let ctx = context()?;
        let css = r#"@IMPORT    "theme/base.css"; @import url(extra.css); body { background: URL("/assets/bg.png"); }"#;

        let rewritten = ctx.rewrite_css(css)?;

        assert!(
            rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Ftheme%2Fbase%2Ecss")
        );
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Fextra%2Ecss"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fassets%2Fbg%2Epng"));
        Ok(())
    }

    #[test]
    fn test_css_url_scanner_preserves_quoted_parentheses_and_rewrites_later_urls() -> Result<()> {
        let ctx = context()?;
        let css = r#".a { background: url("a)b.png"); } .b { background: url(/later.png); }"#;

        let rewritten = ctx.rewrite_css(css)?;

        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Fa%29b%2Epng"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Flater%2Epng"));
        Ok(())
    }

    #[test]
    fn test_malformed_css_url_does_not_suppress_later_independent_rewrite() -> Result<()> {
        let ctx = context()?;
        let css = ".broken { background: url('unterminated'; } .ok { mask: URL(/later.svg); }";

        let rewritten = ctx.rewrite_css(css)?;

        assert!(rewritten.contains("url('unterminated'"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Flater%2Esvg"));
        Ok(())
    }

    #[test]
    fn test_svg_rewrite_strips_scripts_foreign_objects_smil_and_event_handlers() -> Result<()> {
        let ctx = context()?;
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" onload="fetch('https://1.1.1.1')">
            <script>fetch("https://1.1.1.1/leak")</script>
            <foreignObject><iframe src="https://1.1.1.1/frame"></iframe></foreignObject>
            <animate attributeName="href" to="https://1.1.1.1/anim"/>
            <a href="javascript:alert(1)"><image href="/ok.png" onclick="evil()"/></a>
        </svg>"#;

        let rewritten = ctx.rewrite_svg_with_limit(svg, usize::MAX)?;
        assert_absent(&rewritten, "<script");
        assert_absent(&rewritten, "foreignObject");
        assert_absent(&rewritten, "<animate");
        assert_absent(&rewritten, "onload=");
        assert_absent(&rewritten, "onclick=");
        assert_absent(&rewritten, "javascript:");
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fok%2Epng"));
        Ok(())
    }

    #[test]
    fn test_css_rewrite_ignores_urls_and_imports_inside_comments() -> Result<()> {
        let ctx = context()?;
        let css = r#"/* @import "commented.css"; background: url(/commented.png); */ @import url(https://example.com/*/a.css); @import "b.css"; body { background: url(/live.png); }"#;

        let rewritten = ctx.rewrite_css(css)?;

        assert!(rewritten
            .contains(r#"/* @import "commented.css"; background: url(/commented.png); */"#));
        assert!(
            rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2F%2A%2Fa%2Ecss"),
            "unquoted url(...) containing /* must still be rewritten: {rewritten}"
        );
        assert!(
            rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Fb%2Ecss"),
            "subsequent @import after unquoted url(/*) must not be swallowed as comment: {rewritten}"
        );
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Flive%2Epng"));
        Ok(())
    }

    #[test]
    fn test_svg_and_xhtml_strip_prefixed_active_tags_and_inject_bootstrap() -> Result<()> {
        let ctx = context()?;
        let svg = r#"<s:svg xmlns:s="http://www.w3.org/2000/svg" xmlns:x="http://www.w3.org/1999/xlink">
            <s:script>alert(1)</s:script>
            <s:foreignObject><s:iframe src="https://evil.example/"/></s:foreignObject>
            <s:a x:href="java&#x09;script:alert(1)"><s:image x:href="/pic.png" s:onload="evil()"/></s:a>
            <s:a href="&#x01;javascript:alert(2)">x</s:a>
        </s:svg>"#;
        let rewritten_svg = ctx.rewrite_svg_with_limit(svg, usize::MAX)?;
        assert_absent(&rewritten_svg, "s:script");
        assert_absent(&rewritten_svg, "foreignObject");
        assert_absent(&rewritten_svg, "javascript:");
        assert_absent(&rewritten_svg, "onload=");
        assert!(rewritten_svg.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fpic%2Epng"));

        let xhtml_ctx = context()?.with_xhtml_bootstrap_script("window.__rings=1;");
        let xhtml = r#"<h:html xmlns:h="http://www.w3.org/1999/xhtml"><h:head/><h:body><h:script>1</h:script></h:body></h:html>"#;
        let rewritten_xhtml = xhtml_ctx.rewrite_html_with_limit(xhtml, usize::MAX)?;
        assert!(
            rewritten_xhtml.contains("window.__rings=1;"),
            "prefixed XHTML document must receive bootstrap: {rewritten_xhtml}"
        );
        Ok(())
    }

    #[test]
    fn test_css_rewrite_handles_escapes_comments_and_image_set() -> Result<()> {
        let ctx = context()?;
        let css = concat!(
            r#"@\69 "#,
            r#"mp"#,
            r#"ort /* gap */ "a.css"; .x { background: u\72 l(https://example.com/u.png); "#,
            r#"background-image: image-set("b.png" 1x, 'c.png' 2x type("image/png")); }"#,
        );
        let rewritten = ctx.rewrite_css(css)?;
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Fa%2Ecss"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fu%2Epng"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Fb%2Epng"));
        assert!(rewritten.contains("/webview/https%3A%2F%2Fexample%2Ecom%2Fapp%2Fc%2Epng"));
        // `type("image/png")` is inside a nested function call and must stay intact.
        assert!(rewritten.contains(r#"type("image/png")"#));
        Ok(())
    }

    fn assert_absent(haystack: &str, needle: &str) {
        assert!(
            !haystack.contains(needle),
            "unexpected substring {needle:?} in {haystack:?}"
        );
    }
}
