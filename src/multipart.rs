//! Independent HTML documents sharing one PDF and navigation space.
use std::collections::HashMap;

use crate::document::{ParseOptions, StyledDocument};
use crate::template::Template;
use crate::writer::PdfPart;

use crate::{
    Error, HeadingLocation, LayoutTrace, PdfError, RenderDiagnostic, RenderOptions, ResourceBase,
    ResourceResolver, checked_diagnostics, default_resolver, pdf_error, prepare_document,
};

enum HtmlSource<'a> {
    Text(&'a str),
    Bytes(&'a [u8]),
    Template(Template<'a>),
}

/// A borrowed HTML input with an optional document-specific resource base.
pub struct HtmlPart<'a> {
    source: HtmlSource<'a>,
    base: Option<ResourceBase>,
}
impl<'a> HtmlPart<'a> {
    /// Use already-decoded HTML; charset declarations do not re-decode strings.
    pub fn from_html(html: &'a str) -> Self {
        Self {
            source: HtmlSource::Text(html),
            base: None,
        }
    }
    /// Detect the input encoding from its BOM and HTML metadata.
    pub fn from_bytes(bytes: &'a [u8]) -> Self {
        Self {
            source: HtmlSource::Bytes(bytes),
            base: None,
        }
    }
    /// Expand a Jinja template with `data`, as [`crate::render_template`] does; the
    /// templates it names resolve against the part's base.
    pub fn from_template<T: serde::Serialize + ?Sized>(template: &'a str, data: &T) -> Self {
        Self {
            source: HtmlSource::Template(Template::new(template, data)),
            base: None,
        }
    }
    /// Override the common base; distinct document URLs enable URL-scoped links.
    #[must_use]
    pub fn with_base(mut self, base: impl Into<ResourceBase>) -> Self {
        self.base = Some(base.into());
        self
    }
}

/// One part's navigation and diagnostics within a completed multipart PDF.
pub struct PartOutput {
    /// One-based first page in the combined PDF.
    pub first_page: usize,
    /// Number of pages produced by this part.
    pub page_count: usize,
    /// Heading page numbers refer to the combined PDF.
    pub headings: Vec<HeadingLocation>,
    /// Source indices and page indices remain local to this part.
    pub layout: Option<LayoutTrace>,
    /// Input, resource and limit issues for this part.
    pub diagnostics: Vec<RenderDiagnostic>,
}

/// A completed multipart rendering job; the library writes no output files.
pub struct MultipartOutput {
    /// The complete combined PDF byte stream.
    pub pdf: Vec<u8>,
    /// Total pages across all parts.
    pub page_count: usize,
    /// Per-part results in input order.
    pub parts: Vec<PartOutput>,
}

/// Render independent HTML parts in order. Each part begins on a new page.
/// The first part supplies PDF metadata; output image settings apply to the whole job.
/// Each part reads local files only inside the folder its own base names, or the options'
/// `file_root` when set.
pub fn render_parts(
    parts: &[HtmlPart<'_>],
    options: &RenderOptions,
) -> Result<MultipartOutput, Error> {
    render_parts_with_resolvers(parts, options, |base| default_resolver(options, base))
}

/// Render independent parts using a shared caller-supplied resource resolver.
pub fn render_parts_with_resolver(
    parts: &[HtmlPart<'_>],
    options: &RenderOptions,
    resolver: &dyn ResourceResolver,
) -> Result<MultipartOutput, Error> {
    render_parts_with_resolvers(parts, options, |_| resolver)
}

/// Render independent parts, each with the resolver `resolver_for` makes for its base, such
/// as one that reads only that part's folder.
pub fn render_parts_with_resolvers<R: ResourceResolver>(
    parts: &[HtmlPart<'_>],
    options: &RenderOptions,
    resolver_for: impl Fn(&ResourceBase) -> R,
) -> Result<MultipartOutput, Error> {
    if parts.is_empty() {
        return Err(PdfError::EmptyParts.into());
    }
    let mut prepared = Vec::with_capacity(parts.len());
    let mut document_urls = HashMap::new();
    for (index, part) in parts.iter().enumerate() {
        let base = part.base.as_ref().unwrap_or(&options.base);
        let resolver = &resolver_for(base);
        let parse = ParseOptions {
            base,
            additional: &options.stylesheets,
            user: &options.user_stylesheets,
            settings: &options.print,
            capture_fragment_targets: true,
            presentation: crate::style::Presentation::Paged,
            ancestors: &[],
        };
        let in_part = |source| match source {
            Error::Interrupted => source,
            source => Error::Part {
                part: index + 1,
                source: Box::new(source),
            },
        };
        let document = match &part.source {
            HtmlSource::Text(html) => StyledDocument::parse_with_options(html, &parse, resolver),
            HtmlSource::Bytes(bytes) => {
                StyledDocument::parse_bytes_with_options(bytes, &parse, resolver)
            }
            HtmlSource::Template(template) => StyledDocument::parse_with_options(
                &template.expand(base, resolver).map_err(in_part)?,
                &parse,
                resolver,
            ),
        };
        let pair = prepare_document(document, resolver).map_err(in_part)?;
        if let Some(mut url) = pair
            .0
            .navigation()
            .fragment_targets
            .as_ref()
            .and_then(|targets| targets.document_url.clone())
        {
            url.set_fragment(None);
            if let Some(first) = document_urls.insert(url.clone(), index + 1) {
                return Err(Error::DuplicatePartUrl {
                    url,
                    first,
                    second: index + 1,
                });
            }
        }
        prepared.push(pair);
    }
    let definitions: Vec<_> = prepared
        .iter()
        .map(|(document, _)| document.svg_definitions())
        .collect();
    let writer_parts: Vec<_> = prepared
        .iter()
        .zip(&definitions)
        .map(|((document, trace), definitions)| PdfPart {
            trace,
            fonts: &document.styles().fonts,
            navigation: document.navigation(),
            metadata: document.metadata(),
            definitions,
        })
        .collect();
    let encoded = crate::writer::encode_parts_with_diagnostics(&writer_parts, &options.images)
        .map_err(pdf_error)?;
    let mut writer_diagnostics = encoded.diagnostics.into_iter();
    let mut page_count = 0;
    let parts = prepared
        .into_iter()
        .enumerate()
        .map(|(index, (document, trace))| {
            let mut headings = trace.heading_locations(&document.navigation().headings);
            for heading in &mut headings {
                heading.page += page_count;
            }
            let mut diagnostics = document.into_diagnostics();
            diagnostics.extend(
                writer_diagnostics
                    .next()
                    .expect("writer returns diagnostics for every part"),
            );
            let diagnostics =
                checked_diagnostics(diagnostics, options.content_loss).map_err(|source| {
                    Error::Part {
                        part: index + 1,
                        source: Box::new(source),
                    }
                })?;
            let result = PartOutput {
                first_page: page_count + 1,
                page_count: trace.pages.len(),
                headings,
                layout: options.include_layout.then_some(trace),
                diagnostics,
            };
            page_count += result.page_count;
            Ok(result)
        })
        .collect::<Result<_, Error>>()?;
    Ok(MultipartOutput {
        pdf: encoded.pdf,
        page_count,
        parts,
    })
}
