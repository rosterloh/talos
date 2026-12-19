# Changelog fragments

Each pull request adds one file here instead of editing `CHANGELOG.md`, so
parallel branches never conflict on the changelog.

Name it `<name>.<type>.md`, where `<name>` is unique (the PR number or branch
name) and `<type>` is one of `added`, `changed`, `deprecated`, `removed`,
`fixed` or `security`. The body is the Markdown entry, usually one bullet:

```markdown
- CLI: `graph --dot` prints the ROS graph as Graphviz DOT.
```

When `dev` is merged into `main`, the version bump workflow moves every
fragment into the new release section of `CHANGELOG.md` under its type's
heading, and deletes the fragments.
