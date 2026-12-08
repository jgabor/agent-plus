# The docs/ layout

This directory holds the user documentation for Agent+, for people who run
`ap`. Its home page is [`_index.md`](_index.md).

This file isn't a page. It says how the pages are laid out, so that they
read well on GitHub, and a static site generator can build a site from them
with little or no change.

## Sections

```
docs/
├── _index.md          the home page
├── get-started/       what Agent+ is, installing ap, a first agent, concepts
├── guides/            walk-throughs of tasks
├── manuals/           one manual for each area of the product
├── reference/
│   ├── agentfile/     one entry for each Agentfile instruction
│   └── cli/           one page for each ap command
└── security/          the boundary, and each grant
```

- Each section is a directory, and its index page is `_index.md`. The
  home page is `docs/_index.md`.
- Every other page is a Markdown file in its section, named for its subject
  in lowercase words joined by `-`, such as `first-agent.md`.
- A page with images is a directory instead, named as the page would be. It
  holds the page as `index.md`, and its images beside it.

## Front matter

Every page starts with YAML front matter between two `---` lines, as
`get-started/install.md` does:

```yaml
---
title: Install ap
description: What your machine needs to run ap, and when you can get it.
weight: 2
params:
  spec: [sources, build, agent, host-requirements]
---
```

| Key | Meaning |
|---|---|
| `title` | The page's title, in sentence case. The body has no `#` heading of its own, so its sections start at `##`. |
| `description` | One sentence that says what the page is for. A site shows it in lists and search results. |
| `weight` | The page's order within its section, from 1. In a section's `_index.md`, it orders the section among the sections beside it. The home page has none. |
| `params.spec` | The SPEC.md sections the page explains, as a list of their anchors. |

Every key is required, except `weight` on the home page.

An anchor is the part of a link after the `#`, as GitHub makes it from a
heading: lowercase, with spaces as `-`, and punctuation removed. So `share`
names the `SHARE` section of SPEC.md, and `ap-diff` names its `ap diff`
section. List the anchors in the order SPEC.md has them. A page that
explains no section, such as an index page that only links to others, has
an empty list, `[]`.

`params.spec` lets a check find the pages to read again when a section of
SPEC.md changes.

## Links and images

- Link to another page with a relative link to its `.md` file, such as
  `[Install ap](install.md)` or `[Grants](../get-started/concepts.md#grants)`.
  Link to a section through its `_index.md`.
- Link to a file outside `docs/`, such as SPEC.md, by its URL on GitHub,
  because a site has no page for it.
- An image sits beside the page that uses it, and the page links to it by
  its file name.

## Writing a page

- A page explains what SPEC.md says, with examples. It doesn't copy
  SPEC.md's sentences wholesale, and it adds no behavior that SPEC.md
  doesn't state. Where a page and SPEC.md disagree, SPEC.md is right, and
  the page has a bug.
- The pages are for people who run `ap`. How Agent+ itself is built and
  tested stays out of them.
- Write as the rest of the repository does: short sentences, familiar
  words, sentence case, oxford commas, no em dashes, and prose lines of 80
  columns or fewer.

## Building a site

The layout follows the conventions of Hugo, which builds docs.docker.com.

- `_index.md` makes a directory a Hugo section, whose other Markdown files
  are its pages. A page with images is a Hugo leaf bundle, which keeps a
  page together with its files.
- `title`, `description`, and `weight` are Hugo's own front matter fields,
  and Hugo reads a page's custom fields from `params`.
- Hugo resolves the relative links and images with its embedded link and
  image render hooks.

A site built with Hugo takes `docs/` as its content directory, and leaves
this file out:

```toml
contentDir = 'docs'
ignoreFiles = ['/docs/README\.md$']

[markup.goldmark.renderHooks.image]
useEmbedded = 'always'

[markup.goldmark.renderHooks.link]
useEmbedded = 'always'
```

Other generators read the same Markdown and front matter. One that takes a
section's index page from `index.md` needs `_index.md` renamed, or mapped
to it.
