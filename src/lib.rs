//! HTML and CSS to PDF, implemented in Rust.
//!
//! The compatibility corpus is executable with `python3 tests/oracle/run.py`.
//! Malformed, unsupported or unavailable input never makes rendering fail: it is recovered as
//! the specifications' error handling says and reported in [`RenderOutput::diagnostics`].
//! Input past a resource limit degrades too, but where that leaves author content out of the
//! PDF, rendering returns [`Error::ContentLost`] unless [`RenderOptions::content_loss`] is
//! [`ContentLoss::Render`].
//!
//! ```
//! use ferri_pdf::{render_html, RenderOptions};
//! let rendered = render_html("<p>Hello from Rust.</p>", &RenderOptions::default())?;
//! assert_eq!(rendered.page_count, 1);
//! # Ok::<(), ferri_pdf::Error>(())
//! ```
#![forbid(unsafe_code)]

// The shared integration-test helpers name the public API as `ferri_pdf`.
#[cfg(test)]
extern crate self as ferri_pdf;

pub mod resources;

mod document;
mod dom;
mod flex;
mod fonts;
mod graphics;
mod grid;
mod images;
mod layout;
mod multipart;
mod paint;
mod spec_data;
mod style;
mod svg;
mod table;
mod template;
#[cfg(test)]
mod tests;
mod text;
mod work;
mod writer;

pub use multipart::{
    HtmlPart, MultipartOutput, PartOutput, render_parts, render_parts_with_resolver,
    render_parts_with_resolvers,
};

use crate::document::{DocumentError, StyledDocument};
use crate::layout::LayoutError;
use crate::text::TextError;

pub use crate::document::DocumentDiagnostic as RenderDiagnostic;
pub use crate::document::LimitFallback;
pub use crate::fonts::{
    FontDescriptor, FontError, FontFaceStyle, FontFamily, FontId, FontPreferences, FontRange,
    FontSelection, FontSlant, FontStyle, FontSynthesis, FontVariation, FontWeight, FontWidth,
    GenericFamily,
};
pub use crate::graphics::{
    BlendMode, Border, BorderStyle, BoxDecoration, BoxPaint, Clip, ClipBounds, Color, Contour,
    CornerShape, DecorationLine, DecorationPaint, DecorationStyle, DisplayItem, Fill,
    FilterFunction, FilterPaint, INLINE_EDGES, LengthPercentage, MaskComposite, MaskMode,
    MaskPaint, Masks, Outline, OutlineStyle, PlanePaint, Point, Projection, Radii, Rect,
    ScenePaint, Segment, ShadowPaint, ShadowShape, Shape,
};
pub use crate::images::ImageError;
pub use crate::layout::{
    Convergence, Destination, HeadingLocation, LayoutDiagnostic, LayoutTrace, LinkArea, LinkShape,
    TextLine, WorkFallback,
};
#[cfg(file_system)]
pub use crate::resources::FileResolver;
pub use crate::resources::{
    DataResolver, ResolvedResource, Resource, ResourceBase, ResourceError, ResourceMetadata,
    ResourceResolver, Url,
};
#[cfg(feature = "http")]
pub use crate::resources::{LoaderOptions, UrlResolver};
pub use crate::style::{
    ColorScheme, ContrastPreference, Degradation, MotionPreference, PrintPreferences,
    PrintSettings, StyleError,
};
pub use crate::text::{GlyphRun, PositionedGlyph};
pub use crate::writer::{
    ImageDpi, ImageOptions, InvalidImageDpi, InvalidJpegQuality, JpegQuality, PaintDiagnostic,
    PdfError,
};

/// Settings for a rendering job. CSS controls page size and formatting.
#[derive(Clone, Debug, Default)]
pub struct RenderOptions {
    /// Local directory or full document URL for resolving relative resources. The default
    /// names no location: relative references do not resolve and no local file is read.
    pub base: ResourceBase,
    /// The folder [`render_html`], [`render_bytes`] and [`render_parts`] read local files
    /// in, instead of the one `base` names ([`ResourceBase::local_directory`]). The
    /// functions that take a resolver leave local files to it.
    #[cfg(file_system)]
    pub file_root: Option<std::path::PathBuf>,
    /// Additional author stylesheets, appended after document stylesheets.
    pub stylesheets: Vec<String>,
    /// User-origin stylesheets, including accessibility and personal print preferences.
    pub user_stylesheets: Vec<String>,
    /// Physical paper and deterministic media-query preferences.
    pub print: PrintSettings,
    /// Retain the measured layout for diagnostics and integration tooling.
    pub include_layout: bool,
    /// Optional raster encoding controls, applied after layout.
    pub images: ImageOptions,
    /// Whether a render that leaves author content out past a resource limit fails.
    pub content_loss: ContentLoss,
}

/// What rendering does when a resource limit leaves author content out of the PDF, as the
/// diagnostics for which [`RenderDiagnostic::loses_content`] holds report.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ContentLoss {
    /// Return [`Error::ContentLost`] instead of the incomplete PDF.
    #[default]
    Fail,
    /// Return the incomplete PDF, with the losses among its diagnostics.
    Render,
}

/// A completed rendering job. No output file is written by the library.
pub struct RenderOutput {
    /// The complete PDF byte stream.
    pub pdf: Vec<u8>,
    /// Number of PDF pages.
    pub page_count: usize,
    /// Located HTML headings, in document order, with one-based page numbers.
    pub headings: Vec<HeadingLocation>,
    /// Measured page fragments, present only when requested.
    pub layout: Option<LayoutTrace>,
    /// Input, resource and limit issues encountered during rendering.
    pub diagnostics: Vec<RenderDiagnostic>,
}

/// A rendering failure, identified by pipeline stage.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("part {part}: {source}")]
    Part {
        part: usize,
        #[source]
        source: Box<Error>,
    },
    #[error("parts {first} and {second} use the same document URL: {url}")]
    DuplicatePartUrl {
        url: Url,
        first: usize,
        second: usize,
    },
    #[error("image: {0}")]
    Image(#[from] ImageError),
    #[error("resource error: {0}")]
    Resource(#[from] ResourceError),
    #[error("CSS: {0}")]
    Css(#[from] StyleError),
    /// A template that does not compile or render, or names a template that does not load.
    #[error("template: {0}")]
    Template(String),
    #[error("document formatting: {0}")]
    Document(String),
    #[error("layout: {0}")]
    Layout(String),
    #[error("font is not a valid supported OpenType font")]
    InvalidFont,
    #[error("PDF serialization: {0}")]
    Pdf(#[from] PdfError),
    /// [`ResourceResolver::interrupts`] stopped the render; no input causes it.
    #[error("the resource resolver interrupted the render")]
    Interrupted,
    /// Resource limits left author content out of the PDF; holds only those diagnostics.
    #[error("content left out of the PDF: {}", lost_content(diagnostics))]
    ContentLost { diagnostics: Vec<RenderDiagnostic> },
}

fn lost_content(diagnostics: &[RenderDiagnostic]) -> String {
    diagnostics
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// `diagnostics` unless `policy` fails on the content they report lost.
fn checked_diagnostics(
    diagnostics: Vec<RenderDiagnostic>,
    policy: ContentLoss,
) -> Result<Vec<RenderDiagnostic>, Error> {
    if policy == ContentLoss::Fail && diagnostics.iter().any(RenderDiagnostic::loses_content) {
        return Err(Error::ContentLost {
            diagnostics: diagnostics
                .into_iter()
                .filter(RenderDiagnostic::loses_content)
                .collect(),
        });
    }
    Ok(diagnostics)
}

#[cfg(feature = "http")]
type DefaultResolver = UrlResolver;
#[cfg(not(feature = "http"))]
type DefaultResolver = resources::LocalResolver;

#[cfg(file_system)]
impl RenderOptions {
    /// The loader of the local files a document with `base` reads: those inside `file_root`
    /// or, when that is unset, inside the folder `base` names.
    pub fn file_resolver(&self, base: &ResourceBase) -> FileResolver {
        FileResolver {
            root: self.file_root.clone().or_else(|| base.local_directory()),
            ..FileResolver::default()
        }
    }
}

/// The resolver of the functions that take none, for a document with `base`.
#[cfg(feature = "http")]
fn default_resolver(options: &RenderOptions, base: &ResourceBase) -> DefaultResolver {
    UrlResolver::new(LoaderOptions {
        files: options.file_resolver(base),
        ..LoaderOptions::default()
    })
}
#[cfg(all(not(feature = "http"), file_system))]
fn default_resolver(options: &RenderOptions, base: &ResourceBase) -> DefaultResolver {
    options.file_resolver(base)
}
#[cfg(not(file_system))]
fn default_resolver(_: &RenderOptions, _: &ResourceBase) -> DefaultResolver {
    DefaultResolver::default()
}

/// Render an HTML string and its CSS with local, data and, with the `http` feature, HTTP(S)
/// resources; where there is no file system, only data URLs resolve. Local files are read
/// only inside the folder [`RenderOptions::base`] names, or `file_root` when set, and never
/// for content with a remote base.
pub fn render_html(html: &str, options: &RenderOptions) -> Result<RenderOutput, Error> {
    render_with_resolver(html, options, &default_resolver(options, &options.base))
}

/// Render using a caller-supplied resource source, such as an in-memory asset map.
pub fn render_with_resolver(
    html: &str,
    options: &RenderOptions,
    resolver: &dyn ResourceResolver,
) -> Result<RenderOutput, Error> {
    render_document(
        StyledDocument::parse_with_settings(
            html,
            &options.base,
            &options.stylesheets,
            &options.user_stylesheets,
            &options.print,
            resolver,
        ),
        options,
        resolver,
    )
}

/// Render a Jinja template with `data`, a map of names to values, as [`render_html`] renders
/// the HTML it expands to. Values are HTML-escaped unless marked `safe`. The templates it
/// names in `include`, `extends` and `import` resolve against [`RenderOptions::base`] and
/// load as its other resources do, as UTF-8.
pub fn render_template<T: serde::Serialize + ?Sized>(
    template: &str,
    data: &T,
    options: &RenderOptions,
) -> Result<RenderOutput, Error> {
    render_template_with_resolver(
        template,
        data,
        options,
        &default_resolver(options, &options.base),
    )
}

/// Render a Jinja template, loading the templates it names and the document's resources
/// through a caller-supplied resolver.
pub fn render_template_with_resolver<T: serde::Serialize + ?Sized>(
    template: &str,
    data: &T,
    options: &RenderOptions,
    resolver: &dyn ResourceResolver,
) -> Result<RenderOutput, Error> {
    let html = template::Template::new(template, data).expand(&options.base, resolver)?;
    render_with_resolver(&html, options, resolver)
}

/// Render buffered HTML bytes using standards encoding detection.
pub fn render_bytes(bytes: &[u8], options: &RenderOptions) -> Result<RenderOutput, Error> {
    render_bytes_with_resolver(bytes, options, &default_resolver(options, &options.base))
}

/// Render buffered HTML bytes with a caller-supplied resource resolver.
pub fn render_bytes_with_resolver(
    bytes: &[u8],
    options: &RenderOptions,
    resolver: &dyn ResourceResolver,
) -> Result<RenderOutput, Error> {
    render_document(
        StyledDocument::parse_bytes_with_settings(
            bytes,
            &options.base,
            &options.stylesheets,
            &options.user_stylesheets,
            &options.print,
            resolver,
        ),
        options,
        resolver,
    )
}

fn render_document(
    document: Result<StyledDocument, DocumentError>,
    options: &RenderOptions,
    resolver: &dyn ResourceResolver,
) -> Result<RenderOutput, Error> {
    let (document, trace) = prepare_document(document, resolver)?;
    let definitions = document.svg_definitions();
    let encoded = writer::encode_with_diagnostics(
        &writer::PdfPart {
            trace: &trace,
            fonts: &document.styles().fonts,
            navigation: document.navigation(),
            metadata: document.metadata(),
            definitions: &definitions,
        },
        &options.images,
    )
    .map_err(pdf_error)?;
    let headings = trace.heading_locations(&document.navigation().headings);
    let mut diagnostics = document.into_diagnostics();
    diagnostics.extend(encoded.diagnostics.into_iter().flatten());
    Ok(RenderOutput {
        pdf: encoded.pdf,
        headings,
        page_count: trace.pages.len(),
        layout: options.include_layout.then_some(trace),
        diagnostics: checked_diagnostics(diagnostics, options.content_loss)?,
    })
}

fn prepare_document(
    document: Result<StyledDocument, DocumentError>,
    resolver: &dyn ResourceResolver,
) -> Result<(StyledDocument, LayoutTrace), Error> {
    let document = document.map_err(|error| match error {
        DocumentError::Style(error) => Error::Css(error),
        DocumentError::Resource(error) => Error::Css(StyleError::Resource(error)),
        DocumentError::Image(error) => Error::Image(error),
        DocumentError::Formatting(message) => Error::Document(message),
    })?;
    if resolver.interrupts() {
        return Err(Error::Interrupted);
    }
    let (document, trace) =
        layout::layout_document(document, resolver).map_err(|error| match error {
            LayoutError::Text(error) => match *error {
                TextError::Font(FontError::InvalidFont(_)) => Error::InvalidFont,
                TextError::Font(error) => Error::Css(StyleError::Font(error)),
                error => Error::Layout(error.to_string()),
            },
            LayoutError::Style(error) if matches!(*error, StyleError::Font(_)) => {
                Error::Css(*error)
            }
            error => Error::Layout(error.to_string()),
        })?;
    if resolver.interrupts() {
        return Err(Error::Interrupted);
    }
    Ok((document, trace))
}

fn pdf_error(error: PdfError) -> Error {
    match error {
        PdfError::InvalidFont => Error::InvalidFont,
        error => Error::Pdf(error),
    }
}
