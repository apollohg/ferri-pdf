"""Jinja templates rendered with `data`, and the templates they name loading as resources."""
from pathlib import Path

import pytest

import ferri_pdf

REMOTE_BASE = "https://templates.example/quotes/"
LAYOUT = "<h1>{% block title %}{% endblock %}</h1>{% include 'parts/footer.html' %}"
FOOTER = "<h2>{{ footer }}</h2>"


def texts(headings):
    return [heading.text for heading in headings]


def test_data_is_escaped_and_a_dict_keeps_its_order():
    output = ferri_pdf.render(
        "<h1>{{ customer }}</h1>{% for name, value in totals|items %}<h2>{{ name }} {{ value }}</h2>{% endfor %}",
        data={"customer": "<b>Ada</b> & co", "totals": {"subtotal": 100, "gst": 10}},
    )
    assert texts(output.headings) == ["<b>Ada</b> & co", "subtotal 100", "gst 10"], texts(
        output.headings
    )


def test_named_templates_load_inside_the_base_folder(tmp_path: Path):
    (tmp_path / "parts").mkdir()
    (tmp_path / "layout.html").write_text(LAYOUT)
    (tmp_path / "parts/footer.html").write_text(FOOTER)
    (tmp_path.parent / "secret.html").write_text("<h2>secret</h2>")
    options = ferri_pdf.RenderOptions(base=tmp_path)
    template = "{% extends 'layout.html' %}{% block title %}{{ title }}{% endblock %}"
    output = ferri_pdf.render(template, options, data={"title": "Quote 42", "footer": "Thanks"})
    assert texts(output.headings) == ["Quote 42", "Thanks"], texts(output.headings)
    with pytest.raises(ferri_pdf.RenderError, match="outside the allowed folder") as raised:
        ferri_pdf.render("{% include '../secret.html' %}", options, data={})
    assert "../secret.html" in str(raised.value), str(raised.value)


def test_named_templates_reach_fetch():
    requested = []

    def fetch(url):
        requested.append(url)
        return {f"{REMOTE_BASE}header.html": b"<h1>{{ name }}</h1>"}.get(url)

    options = ferri_pdf.RenderOptions(base_url=f"{REMOTE_BASE}quote.html", fetch=fetch)
    output = ferri_pdf.render(
        "{% include 'header.html' %}{% include 'missing.html' ignore missing %}",
        options,
        data={"name": "Ada"},
    )
    assert texts(output.headings) == ["Ada"], texts(output.headings)
    assert requested == [f"{REMOTE_BASE}header.html", f"{REMOTE_BASE}missing.html"], requested


def test_template_parts_resolve_against_their_own_base(tmp_path: Path):
    for folder, title in (("cover", "Cover"), ("body", "Body")):
        (tmp_path / folder).mkdir()
        (tmp_path / folder / "title.html").write_text(f"<h1>{title} {{{{ number }}}}</h1>")
    output = ferri_pdf.render_parts([
        ferri_pdf.Part("{% include 'title.html' %}", base=tmp_path / "cover", data={"number": 1}),
        ferri_pdf.Part("{% include 'title.html' %}", base=tmp_path / "body", data={"number": 2}),
        "<h1>Appendix</h1>",
    ])
    headings = [heading.text for part in output.parts for heading in part.headings]
    assert headings == ["Cover 1", "Body 2", "Appendix"], headings


def test_invalid_templates_and_data_raise():
    with pytest.raises(TypeError, match="a template must be str, not bytes"):
        ferri_pdf.render(b"<h1>{{ name }}</h1>", data={"name": "Ada"})
    with pytest.raises(TypeError, match="not JSON serializable"):
        ferri_pdf.render("<h1>{{ name }}</h1>", data={"name": object()})
    with pytest.raises(ValueError, match="Out of range float values"):
        ferri_pdf.Part("<h1>{{ total }}</h1>", data={"total": float("nan")})
    with pytest.raises(ferri_pdf.RenderError, match="must be a map of names to values"):
        ferri_pdf.render("<h1>{{ name }}</h1>", data=["Ada"])
    with pytest.raises(ferri_pdf.RenderError, match=r"syntax error.*<template>:1"):
        ferri_pdf.render("<h1>{{ name }</h1>", data={"name": "Ada"})
