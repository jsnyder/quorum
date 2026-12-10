# Engineering principles

What every change to quorum is held to, and what every reviewer is asked to
check. quorum's own reviews get a short form of this list through
`.quorum/review.toml` (`[project] notes`); CodeRabbit and codex read it
through `CLAUDE.md`. Existing code that breaks one of these is a bug to fix
when found, not a precedent.

quorum is a local CLI, not a service, so this is not the Twelve-Factor App.
It takes the factors that apply to a CLI (config, backing services,
artifacts, logs, compatibility) and leaves out the ones that do not
(port binding, process scaling, disposability).

## 1. Fail fast with useful output

When something the user configured or asked for fails, the run says so and
exits non-zero. The message names what failed (the file, the value, the
provider's own error, redacted) and the way out (the flag, the command, the
fix). A failure is never only a `tracing::warn!`: that is hidden at the
default log level.

The one exception is the documented default for a missing optional input
(no API key means AST-only), and it is announced on stderr.

What this rules out:

- a value that does not parse, read as its default (a bad threshold, an
  unknown enum value, a malformed config key);
- a file, directory or manifest that cannot be read, skipped;
- an `Err` turned into `None`, `unwrap_or_default()` or `let _ =` with no
  message;
- a fallback to a weaker path (a built-in instead of an override, the
  single prompt instead of the axes) that nothing announces.

## 2. A partial result says it is partial

A run that did less than it was asked (a file that failed, a model call
that failed, a file kept from the model) names what was left out, and why,
in the human output, the JSON `_meta`, and the exit code (3).

## 3. Config is separate from code, and resolved in one place

Settings come from flags, environment variables and config files, never
from constants that vary by machine. Each setting is resolved at one
chokepoint (the state directory only in `src/state_dir.rs`). Precedence is
documented. Secrets never appear in argv, logs or output.

## 4. The model provider is an attached resource

One OpenAI-compatible client, chosen by URL and key. No provider-specific
code paths, so switching providers is a config change.

## 5. The binary carries what it needs

Rules, skills and prompts are compiled into the binary. A release must not
depend on the source tree or build directory it was built from. Evals run
on the binary that ships.

## 6. stdout is data, stderr is for people

Results go to stdout (JSON when piped). Progress, notes and errors go to
stderr. See `DESIGN.md`.

## 7. State files stay readable across versions

`feedback.jsonl`, `reviews.jsonl`, the calibrator model and the other state
files outlive the binary that wrote them. New fields get defaults; a file
the binary cannot read is an error naming the file and what to do, never a
silent reset.
