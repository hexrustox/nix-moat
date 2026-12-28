# Commits

Create commits with `convco commit`. It builds a Conventional Commits message and creates the commit through git.

Stage changes before committing:

```sh
git add <paths...>
convco commit --feat -m "<subject>"
```

If `convco commit` fails, it can leave a recovery file at `$(git rev-parse --git-dir)/CONVCO_MSG`. A stale recovery file makes the next run prompt and panic when stdin is not a terminal. Clear it before retrying:

```sh
rm -f "$(git rev-parse --git-dir)/CONVCO_MSG"
```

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
