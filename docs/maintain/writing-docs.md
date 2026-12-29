# Write docs

How pages in `docs/` are organized and how they look. Write for a person who
has two minutes.

## Where a page goes

```text
docs/
  README.md     start page: "I want to ..."
  guides/       do a task with the library
  reference/    look up fields, events, errors and support
  protocol/     write an SDK in another language
  architecture/ design, trust boundary and delivery plan
  maintain/     change, test and release this repository
  evidence/     dated results of live tests
```

| Question | Folder |
| --- | --- |
| Does it show how to do something? | `guides/` |
| Does it list rules or values? | `reference/` |
| Is it only about the wire protocol? | `protocol/` |
| Does it explain the design or the delivery plan? | `architecture/` |
| Does only a maintainer need it? | `maintain/` |
| Does it prove that something was tested? | `evidence/` |

- One page, one topic. Name the file after the topic: `guides/images.md`.
- Only `README.md` and signposts to moved pages live directly in `docs/`.
- Add every new page to the [start page](../README.md).

## How a page looks

1. A title and one sentence: what this page is for.
2. The most common task, with code that runs.
3. Rules and options as lists or tables.
4. Rare details at the end, under their own heading or in `<details>`.

| Rule | Limit |
| --- | --- |
| Sentence | One idea, under 20 words |
| Paragraph or list item | At most 45 words |
| Paragraph or list item | At most 3 sentences |
| Table cell | At most 25 words |
| Table cell | A few words, no paragraphs |
| Guide page | Under 900 words |
| Reference page | Under 2,000 words |

The paragraph, list item and table cell limits also apply to `README.md`,
`VISION.md`, `docs/examples/python/*/README.md` and `src/sdks/python/README.md`.
The documentation style test checks these pages.

Pages in `evidence/` have no length limit. Put a summary table on top: date,
OS, CLI version and result.

## What to use when

| You explain ... | Use |
| --- | --- |
| Steps in order | Numbered list |
| Options or differences | Table |
| A flow or a decision | Mermaid diagram |
| A call or a setting | Code example |
| Where something is | Path or file tree |

## Icons

| Icon | Meaning |
| :---: | --- |
| ✅ | Yes, supported |
| ❌ | No, refused |
| ⚠️ | Warning or limit |
| 💡 | Tip |

Use no other icons.

## Keep it true

- Never drop or soften a limit, a warning or a security statement to save space.
- Check code examples and paths against the code.
- Use plain words. Explain a technical term where it first appears.

## Move or rename a page

Code, released packages and other projects link to these pages.

1. Search for the old path and its headings: `git grep "old-page.md"`.
2. Change every link in the repository.
3. Check all release tags for links to the old page on `main`:

   ```sh
   git grep -n -F 'blob/main/docs/old-page.md' $(git tag --list)
   ```

4. Leave a signpost only if a released package links to that old path on `main`, or
   if `CHANGELOG.md` links to it. Released changelog text never changes.
   Keep each old anchor:

```markdown
# Images

This page moved.

| Section | New page |
| --- | --- |
| <a id="attach-an-image"></a>Attach an image | [Images](guides/images.md) |
```
