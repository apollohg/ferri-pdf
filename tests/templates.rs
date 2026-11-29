//! Jinja templates expand with their data before parsing; the templates they name load through
//! the render's resolver, under its file policy.
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use ferri_pdf::{
    Error, HtmlPart, RenderOptions, RenderOutput, Resource, ResourceBase, ResourceError,
    ResourceResolver, Url, render_parts, render_template, render_template_with_resolver,
};

const LAYOUT: &str = "<h1>{% block title %}{% endblock %}</h1>{% include 'parts/footer.html' %}";
const FOOTER: &str = "<h2>{{ footer }}</h2>";
const SECRET: &str = "<h2>secret</h2>";
const OUTSIDE_FOLDER: &str = "outside the allowed folder";

/// A temporary `root` folder holding the layout and its partials, with `secret.html` beside it.
struct Templates {
    directory: PathBuf,
    root: PathBuf,
}
impl Templates {
    fn new(case: &str) -> Self {
        let directory =
            std::env::temp_dir().join(format!("ferri-pdf-templates-{case}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let root = directory.join("root");
        fs::create_dir_all(root.join("parts")).unwrap();
        fs::write(root.join("layout.html"), LAYOUT).unwrap();
        fs::write(root.join("parts/footer.html"), FOOTER).unwrap();
        fs::write(directory.join("secret.html"), SECRET).unwrap();
        Self { directory, root }
    }
    fn options(&self) -> RenderOptions {
        RenderOptions {
            base: self.root.as_path().into(),
            ..RenderOptions::default()
        }
    }
}
impl Drop for Templates {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn heading_texts(output: &RenderOutput) -> Vec<&str> {
    output
        .headings
        .iter()
        .map(|heading| heading.text.as_str())
        .collect()
}

fn template_failure(rendered: Result<RenderOutput, Error>, case: &str) -> String {
    match rendered {
        Err(Error::Template(message)) => message,
        Err(error) => panic!("{case}: expected a template error, got {error:?}"),
        Ok(output) => panic!(
            "{case}: expected a template error, rendered {:?}",
            heading_texts(&output)
        ),
    }
}

/// The bindings and the command line pass data as JSON; its keys are out of alphabetical order.
const INVOICE: &str = r#"{
    "customer": "<b>Ada</b> & co",
    "lines": ["Awning", "Brackets"],
    "totals": {"subtotal": 100, "gst": 10}
}"#;

#[test]
fn data_is_html_escaped_and_json_maps_keep_their_key_order() {
    let invoice: minijinja::Value = serde_json::from_str(INVOICE).unwrap();
    let template = "<h1>{{ customer }}</h1>\
        {% for line in lines %}<h2>{{ loop.index }}. {{ line }}</h2>{% endfor %}\
        {% for name, value in totals|items %}<h3>{{ name }} {{ value }}</h3>{% endfor %}\
        <h4>{{ '<i>trusted</i>'|safe }}</h4>";
    let output = render_template(template, &invoice, &RenderOptions::default())
        .unwrap_or_else(|error| panic!("the invoice template must render: {error}"));
    assert_eq!(
        heading_texts(&output),
        [
            "<b>Ada</b> & co",
            "1. Awning",
            "2. Brackets",
            "subtotal 100",
            "gst 10",
            "trusted",
        ],
        "a value prints as text unless marked safe, and a JSON object keeps its key order"
    );
}

#[test]
fn named_templates_resolve_against_the_base_folder() {
    let templates = Templates::new("base");
    let template = "{% extends 'layout.html' %}{% block title %}{{ title }}{% endblock %}";
    let data = BTreeMap::from([("title", "Quote 42"), ("footer", "Thanks")]);
    let output = render_template(template, &data, &templates.options())
        .unwrap_or_else(|error| panic!("the layout and its include must load: {error}"));
    assert_eq!(
        heading_texts(&output),
        ["Quote 42", "Thanks"],
        "a partial included by the layout resolves against the base, not the layout's folder"
    );
}

#[test]
fn named_templates_outside_the_file_root_are_refused() {
    let templates = Templates::new("outside");
    let data = BTreeMap::from([("footer", "Thanks")]);
    let message = template_failure(
        render_template(
            "<h1>Quote</h1>{% include '../secret.html' %}",
            &data,
            &templates.options(),
        ),
        "an include above the base folder",
    );
    assert!(
        message.contains("../secret.html") && message.contains(OUTSIDE_FOLDER),
        "the error must name the include and say {OUTSIDE_FOLDER:?}: {message}"
    );
    let output = render_template(
        "<h1>Quote</h1>{% include '../secret.html' ignore missing %}{% include 'parts/footer.html' %}",
        &data,
        &templates.options(),
    )
    .unwrap_or_else(|error| panic!("an ignored missing include must not fail: {error}"));
    assert_eq!(heading_texts(&output), ["Quote", "Thanks"]);
    let message = template_failure(
        render_template(
            "{% include 'parts/footer.html' %}",
            &data,
            &RenderOptions::default(),
        ),
        "an include without a base",
    );
    assert!(
        message.contains("parts/footer.html") && message.contains("no base URL"),
        "without a base no template resolves: {message}"
    );
}

#[test]
fn invalid_templates_and_data_fail_with_their_cause() {
    let data = BTreeMap::from([("name", "Ada")]);
    let message = template_failure(
        render_template("<h1>{{ name }</h1>", &data, &RenderOptions::default()),
        "an unclosed expression",
    );
    assert!(
        message.contains("syntax error") && message.contains("<template>:1"),
        "the error must say where the template is invalid: {message}"
    );
    let message = template_failure(
        render_template("<h1>{{ name }}</h1>", &["Ada"], &RenderOptions::default()),
        "a list as data",
    );
    assert!(
        message.contains("must be a map") && message.contains("sequence"),
        "data that is not a map must be refused by kind: {message}"
    );
}

#[test]
fn a_failing_template_part_names_its_part() {
    let templates = Templates::new("parts");
    let data = BTreeMap::from([("footer", "Thanks")]);
    let rendered = render_parts(
        &[
            HtmlPart::from_template("{% include 'parts/footer.html' %}", &data)
                .with_base(templates.root.as_path()),
            HtmlPart::from_template("{% include 'missing.html' %}", &data)
                .with_base(templates.root.as_path()),
        ],
        &RenderOptions::default(),
    );
    match rendered {
        Err(Error::Part { part: 2, source }) => {
            let Error::Template(message) = *source else {
                panic!("part 2 must fail as a template: {source:?}");
            };
            assert!(
                message.contains("missing.html"),
                "the error must name the missing template: {message}"
            );
        }
        Err(error) => panic!("expected part 2 to fail, got {error:?}"),
        Ok(output) => panic!(
            "expected part 2 to fail, rendered {} pages",
            output.page_count
        ),
    }
}

const REMOTE_BASE: &str = "https://cdn.example/templates/";
const LOCAL_FROM_REMOTE: &str = "the content that names it is not local";
/// `{% include 'parts/footer.html' %}`, which a `data:` URL's text would otherwise expand in
/// the template naming it.
const FOOTER_INCLUDE_BASE64: &str = "eyUgaW5jbHVkZSAncGFydHMvZm9vdGVyLmh0bWwnICV9";

/// Remote templates from memory, at their own URL, and local files as the default resolver
/// reads them.
struct RemoteAndLocal {
    remote: BTreeMap<String, String>,
    local: ferri_pdf::FileResolver,
}
impl ResourceResolver for RemoteAndLocal {
    fn resolve(&self, reference: &str, base: &ResourceBase) -> Result<Resource, ResourceError> {
        let url = base.resolve(reference)?;
        match self.remote.get(url.as_str()) {
            Some(text) => Ok(Resource {
                bytes: text.clone().into_bytes(),
                base: ResourceBase::Url(url),
            }),
            None => self.local.resolve(reference, base),
        }
    }
}

#[test]
fn a_remote_template_reads_no_local_template() {
    let templates = Templates::new("remote");
    let options = templates.options();
    let data = BTreeMap::from([("footer", "Thanks")]);
    let remote = |name: &str| format!("{REMOTE_BASE}{name}");
    let resolver = RemoteAndLocal {
        remote: BTreeMap::from([
            (
                remote("banner.html"),
                "<h1>Banner</h1>{% include '{}' %}".replace("{}", &remote("logo.html")),
            ),
            (remote("logo.html"), "<h2>Logo</h2>".to_owned()),
            (
                remote("direct.html"),
                "{% include 'parts/footer.html' %}".to_owned(),
            ),
            (
                remote("through-data.html"),
                format!("{{% include 'data:text/html;base64,{FOOTER_INCLUDE_BASE64}' %}}"),
            ),
            (
                remote("layout.html"),
                "{% extends 'layout.html' %}".to_owned(),
            ),
        ]),
        local: options.file_resolver(&options.base),
    };
    let output = render_template_with_resolver(
        &format!(
            "{{% include '{}' %}}{{% include 'parts/footer.html' %}}",
            remote("banner.html")
        ),
        &data,
        &options,
        &resolver,
    )
    .unwrap_or_else(|error| panic!("a remote template naming a remote one must load: {error}"));
    assert_eq!(
        heading_texts(&output),
        ["Banner", "Logo", "Thanks"],
        "the local document still reads its own local partial beside the remote ones"
    );
    for (case, name) in [
        ("an include", "direct.html"),
        (
            "an include through a data URL it names",
            "through-data.html",
        ),
        ("an extends", "layout.html"),
    ] {
        let message = template_failure(
            render_template_with_resolver(
                &format!("{{% include '{}' ignore missing %}}", remote(name)),
                &data,
                &options,
                &resolver,
            ),
            case,
        );
        assert!(
            message.contains(LOCAL_FROM_REMOTE),
            "{case} of a local template by remote content must be refused, even when ignored \
             as missing: {message}"
        );
    }
}

/// Like the JavaScript package's resources: a URL not yet supplied is recorded and the render
/// interrupted, for the caller to supply what was recorded and render again.
#[derive(Default)]
struct Supplied {
    templates: BTreeMap<String, String>,
    missing: RefCell<Vec<Url>>,
}
impl ResourceResolver for Supplied {
    fn resolve(&self, reference: &str, base: &ResourceBase) -> Result<Resource, ResourceError> {
        let url = base.resolve(reference)?;
        if let Some(text) = self.templates.get(url.as_str()) {
            return Ok(Resource {
                bytes: text.clone().into_bytes(),
                base: ResourceBase::Url(url),
            });
        }
        self.missing.borrow_mut().push(url.clone());
        Err(ResourceError::Unavailable {
            url,
            reason: "not fetched yet".into(),
        })
    }
    fn interrupts(&self) -> bool {
        !self.missing.borrow().is_empty()
    }
}

#[test]
fn a_resolver_that_lacks_a_named_template_interrupts_the_render() {
    const BASE: &str = "https://example.com/quotes/";
    let options = RenderOptions {
        base: ResourceBase::Url(Url::parse(&format!("{BASE}quote.html")).unwrap()),
        ..RenderOptions::default()
    };
    let template = "{% include 'header.html' %}{% include 'footer.html' ignore missing %}";
    let data = BTreeMap::from([("name", "Ada")]);
    let mut resolver = Supplied::default();
    match render_template_with_resolver(template, &data, &options, &resolver) {
        Err(Error::Interrupted) => {}
        Err(error) => panic!("an unsupplied include must interrupt, got {error:?}"),
        Ok(output) => panic!(
            "an unsupplied include must interrupt, rendered {:?}",
            heading_texts(&output)
        ),
    }
    let missing: Vec<String> = resolver
        .missing
        .take()
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(
        missing,
        [format!("{BASE}header.html")],
        "the render stops at the first include it cannot load"
    );
    resolver
        .templates
        .insert(missing[0].clone(), "<h1>{{ name }}</h1>".into());
    match render_template_with_resolver(template, &data, &options, &resolver) {
        Err(Error::Interrupted) => {}
        Err(error) => panic!("the ignored include must still be asked for, got {error:?}"),
        Ok(output) => panic!(
            "the ignored include must still be asked for, rendered {:?}",
            heading_texts(&output)
        ),
    }
    let missing: Vec<String> = resolver
        .missing
        .take()
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(missing, [format!("{BASE}footer.html")]);
    resolver
        .templates
        .insert(missing[0].clone(), "<h2>footer</h2>".into());
    let output = render_template_with_resolver(template, &data, &options, &resolver)
        .unwrap_or_else(|error| panic!("with both supplied the render completes: {error}"));
    assert_eq!(heading_texts(&output), ["Ada", "footer"]);
}

#[test]
fn command_line_data_expands_every_input_as_a_template() {
    let templates = Templates::new("command-line");
    fs::write(
        templates.root.join("quote.html"),
        "{% extends 'layout.html' %}{% block title %}{{ customer }}{% endblock %}",
    )
    .unwrap();
    fs::write(
        templates.root.join("terms.html"),
        "<h1>{{ lines|join(', ') }}</h1>",
    )
    .unwrap();
    fs::write(
        templates.root.join("data.json"),
        r#"{"customer": "Ada", "lines": ["Awning", "Brackets"], "footer": "Thanks"}"#,
    )
    .unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_ferri-pdf"))
        .args([
            "quote.html",
            "quote.pdf",
            "--data",
            "data.json",
            "--part",
            "terms.html",
            "--headings",
            "headings.json",
        ])
        .current_dir(&templates.root)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "the command must render the templates: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let headings: Vec<serde_json::Value> =
        serde_json::from_slice(&fs::read(templates.root.join("headings.json")).unwrap()).unwrap();
    let texts: Vec<&str> = headings
        .iter()
        .map(|heading| heading["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        ["Ada", "Thanks", "Awning, Brackets"],
        "the input and the part both expand with the data"
    );
}
