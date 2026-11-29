//! Jinja templates expanded into the HTML a render parses. The templates a template names
//! load through the render's resolver against its base, under the same file and network
//! policy as the document's other resources.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use minijinja::value::{Serde, ValueKind};
use minijinja::{AutoEscape, Environment, ErrorKind, Value};
use serde::Serialize;

use crate::{Error, ResourceBase, ResourceResolver};

/// The name errors give the template passed to the render, as Jinja2 names one from a string.
const ROOT_NAME: &str = "<template>";
const BYTE_ORDER_MARK: char = '\u{FEFF}';
const NOT_UTF8: &str = "not UTF-8";

/// A template's text and the data it renders with.
pub(crate) struct Template<'a> {
    source: &'a str,
    data: Value,
}

/// A template another one named, by the outcome of resolving that name.
enum Named {
    /// Named by the last render and not yet resolved.
    Requested,
    Loaded(String),
    Unavailable(String),
}

type NamedTemplates = Arc<Mutex<BTreeMap<String, Named>>>;

impl<'a> Template<'a> {
    pub(crate) fn new<T: Serialize + ?Sized>(source: &'a str, data: &T) -> Self {
        Self {
            source,
            data: Value::from(Serde(data)),
        }
    }

    /// The HTML the template renders to. A render stops at the first template it names that
    /// is not resolved yet, or passes over it with `ignore missing`; what it named is resolved
    /// against `base` and it renders again, until it names nothing new.
    pub(crate) fn expand(
        &self,
        base: &ResourceBase,
        resolver: &dyn ResourceResolver,
    ) -> Result<String, Error> {
        if self.data.kind() != ValueKind::Map {
            return Err(Error::Template(format!(
                "data must be a map of names to values, not {}",
                self.data.kind()
            )));
        }
        let named = NamedTemplates::default();
        let mut environment = Environment::new();
        environment.set_auto_escape_callback(|_| AutoEscape::Html);
        environment.set_loader({
            let named = Arc::clone(&named);
            move |name| Ok(load(&named, name))
        });
        environment
            .add_template(ROOT_NAME, self.source)
            .map_err(|error| template_error(&error, &lock(&named)))?;
        loop {
            let rendered = environment
                .get_template(ROOT_NAME)
                .and_then(|template| template.render(&self.data));
            let requested: Vec<String> = lock(&named)
                .iter()
                .filter(|(_, template)| matches!(template, Named::Requested))
                .map(|(name, _)| name.clone())
                .collect();
            if requested.is_empty() {
                if resolver.interrupts() {
                    return Err(Error::Interrupted);
                }
                return rendered.map_err(|error| template_error(&error, &lock(&named)));
            }
            for name in requested {
                let template = match resolver.resolve(&name, base) {
                    Ok(resource) => match String::from_utf8(resource.bytes) {
                        Ok(text) => Named::Loaded(match text.strip_prefix(BYTE_ORDER_MARK) {
                            Some(text) => text.to_owned(),
                            None => text,
                        }),
                        Err(_) => Named::Unavailable(NOT_UTF8.to_owned()),
                    },
                    Err(error) => Named::Unavailable(error.to_string()),
                };
                lock(&named).insert(name, template);
            }
        }
    }
}

fn lock(named: &NamedTemplates) -> std::sync::MutexGuard<'_, BTreeMap<String, Named>> {
    named.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The loader's answer for `name`: an unresolved name is recorded and, for now, not found.
fn load(named: &NamedTemplates, name: &str) -> Option<String> {
    let mut named = lock(named);
    match named.get(name) {
        Some(Named::Loaded(text)) => Some(text.clone()),
        Some(Named::Unavailable(_) | Named::Requested) => None,
        None => {
            named.insert(name.to_owned(), Named::Requested);
            None
        }
    }
}

/// The error with its causes, which name the included template that failed. Jinja reports a
/// missing template without its loader's reason, so a template not found also gives the
/// reasons the named templates that did not resolve were unavailable.
fn template_error(error: &minijinja::Error, named: &BTreeMap<String, Named>) -> Error {
    let causes: Vec<&dyn std::error::Error> =
        std::iter::successors(Some(error as &dyn std::error::Error), |error| {
            error.source()
        })
        .collect();
    let not_found = causes.iter().any(|cause| {
        cause
            .downcast_ref::<minijinja::Error>()
            .is_some_and(|cause| cause.kind() == ErrorKind::TemplateNotFound)
    });
    let message = causes
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ");
    let reasons = named.iter().filter_map(|(name, template)| match template {
        Named::Unavailable(reason) if not_found => {
            Some(format!("; {name} is unavailable: {reason}"))
        }
        _ => None,
    });
    Error::Template(std::iter::once(message).chain(reasons).collect())
}
