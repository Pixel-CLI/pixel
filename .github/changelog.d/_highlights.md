Pixel 0.12.3 makes the code graph follow Ruby test suites and TypeScript imports much further, and narrows `what-changed` risk to the callers that can actually be reached. Graphs rebuild once on first use.

### Highlights

- RSpec and Rails tests now link to the code they exercise: `described_class`, `let`/`subject` helpers, example-group and reopened `ActiveSupport::TestCase` helpers, and interactor `Klass.call`, so `who-calls` and `what-changed --tests` list the specs and tests behind a change.
- TS/JS imports resolve through `tsconfig.json` `paths` and `baseUrl`, through workspace packages the repository holds, and through injected or typed class fields, instead of staying unresolved or guessing a same-named method.
- `what-changed` leaves same-file callers out of `risk`, raises it only for unresolved sites that may reach the method, reports one uncovered range per hunk, and sets `epistemics.lower_bound` when that risk is a lower bound.
