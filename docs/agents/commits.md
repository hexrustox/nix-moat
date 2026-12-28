# Commits

Create commits with `convco commit`. It builds a Conventional Commits message and creates the commit through git.

Write the subject in the imperative mood and start the description with a lowercase letter.

Pass the type and description directly so the command runs without interactive input:

```sh
convco commit --feat -m "<subject>"
convco commit --fix -s <scope> -m "<subject>"
convco commit --docs -m "<subject>"
convco commit --feat --breaking -m "<subject>"
```

Pass `-m` again for body paragraphs:

```sh
convco commit --feat -m "<subject>" -m "<body>"
```

Pass extra git commit arguments after `--`:

```sh
convco commit --docs -m "<subject>" -- <git-args...>
```

Run `convco commit --help` for all type flags, scopes, breaking-change options, and footers.
