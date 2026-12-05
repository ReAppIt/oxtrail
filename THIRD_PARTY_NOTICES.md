# Third-party notices

Oxtrail is MIT licensed (see `LICENSE`). Code copied or adapted from another
project keeps that project's license: each such source is listed here with its
license text, and each copied file starts with a line naming its source.

The Rust crates linked into the binary are listed with their license texts in `RUST_LICENSES.md`,
which the image build generates from `Cargo.lock` with cargo-about and installs beside this file in
`/usr/share/doc/oxtrail/`.

The npm packages bundled into the dashboard are listed with their license texts in the file
`vp run build` writes to `apps/app/dist/licenses.md`, which the binary serves at `/licenses.md`
(linked from Account in the dashboard). The packages below are bundled without being listed there.

## PostHog

`src/persons/mod.rs` and `src/persons/store.rs` adapt the person rules of
[PostHog](https://github.com/PostHog/posthog)'s ingestion
(`nodejs/src/ingestion/common/persons/`, `nodejs/src/common/persons/`,
`nodejs/src/common/utils/`): property lists, distinct-ID rules, merge and
property-update logic, and the person UUID namespace. `src/errors/mod.rs`
adapts cymbal (`rust/cymbal`, "Copyright (c) 2023 PostHog"): frame resolution
without symbol files, the V2 fingerprint and the properties written back on
exceptions. `src/logs/mod.rs` adapts capture-logs (`rust/capture-logs`, same
notice): token rules, body decoding and the log row. `src/replay/mod.rs` adapts
capture's recordings rules (`rust/capture`) and the replay ingestion's block
summary and activity segmenter (`nodejs/src/ingestion/pipelines/sessionreplay/`).
`src/retention.rs` adapts the retention periods and the recordings list's expiry
(`posthog/session_recordings/data_retention.py`, `posthog/models/team/logs_retention.py`).
`src/definitions.rs` adapts the property definitions service (`rust/property-defs-rs`):
what each event defines, the properties it skips and how a property's type is decided.
`src/errors/symbols.rs` adapts cymbal's JavaScript frame resolution (`rust/cymbal`): the
resolved frame, its context lines, the failures and the release an exception belongs to; and its
Apple frame resolution: the image an address belongs to, the address looked up and the failures.
`src/errors/apple.rs` adapts cymbal's Apple and native frames (`rust/cymbal/src/core/types/langs/`):
debug images, the failure frame, what counts as Apple's code and its list of system modules.
`src/errors/ids.rs` adapts the raw frame ids of cymbal's frames for each platform, and
`src/errors/formulas.rs` its fingerprint (`rust/cymbal/src/core/stages/grouping/`) as it read Java,
Hermes and Apple frames, to look earlier issues up newest first.
`src/errors/container.rs` adapts the symbol data format of `posthog-symbol-data`
(`rust/common/symbol_data`). `src/errors/symbols.rs` and `tests/symbols.rs` include a test
case of PostHog's CLI (`cli/tests/_cases/inject`).
`src/query/web_vitals.rs` adapts the web vitals path breakdown
(`products/web_analytics/backend/hogql_queries/web_vitals_path_breakdown.py`): its bands, thresholds
and order. `src/replay/filters.rs` adapts the recordings list's event, property and console log
filters (`posthog/session_recordings/queries/`). `src/geoip.rs` adapts the GeoIP transformation
(`nodejs/src/cdp/templates/_transformations/geoip/`): the properties it adds and the keys it clears.
`src/groups/mod.rs` adapts the ingestion's group steps (`nodejs/src/ingestion/common/steps/event-processing/groups.ts`,
`nodejs/src/ingestion/common/groups/`, `nodejs/src/common/groups/group-type-manager.ts`): type indexes,
`$group_<index>` and `$groupidentify`'s updates. `src/groups/api.rs` adapts the groups API
(`products/groups/backend/`): its routes, their validation and messages.
`apps/app/src/components/live-tail.tsx` adapts the logs viewer's live tail
(`products/logs/frontend/components/LogsViewer/data/logsViewerDataLogic.ts`): its poll interval and back-off, the
250-line cap, the merge by uuid and newest first, and what stops it.
`src/query/formula.rs` adapts the trends formulas (`posthog/hogql_queries/utils/formula_ast.py`,
`products/product_analytics/backend/hogql_queries/trends/trends_query_runner.py`): the arithmetic a
formula allows, its refusals and their messages, and the rows a formula gives per breakdown value and
compare period.
`src/flags/` adapts the flags service (`rust/feature-flags`): the hashing and bucketing
(`flag_matching_utils.rs`, `v1_bucketing.rs`), the condition walk, reasons and property
overrides (`flag_matching.rs`, `flag_match_reason.rs`, `handler/properties.rs`), the property operators and
relative dates (`property_matching.rs`, `relative_date.rs`), the flag models (`flag_models.rs`,
`property_models.rs`, `flag_operations.rs`), dependency stages (`graph_utils.rs`, `cache_builder.rs`), the
runtime detection (`handler/flags.rs`, `utils/user_agent.rs`), experience continuity's hash key overrides
(`flag_matching_utils.rs`, `flag_matching.rs`, `tests/test_experience_continuity.rs`), the busy pool's 504
(`api/errors.rs`) and their test vectors; `src/flags/eval/analysis.rs` the condition analysis of a test evaluation
(`api/types.rs`, `build_condition_analysis`); `src/intake/local.rs` the local-evaluation definitions' routes,
authentication, etag and errors (`api/flag_definitions.rs`, `api/errors.rs`); `src/api/flags/remote.rs` the
remote-config endpoint (`api/remote_config.rs`).
`src/flags/local.rs` adapts the local-evaluation body and its dependency chains
(`products/feature_flags/backend/local_evaluation.py`); `src/flags/status.rs` the flag status checker and rollout
summary (`products/feature_flags/backend/flag_status.py`, `facade/filters.py`); `src/api/flags/evaluation.rs` the
`evaluation_reasons`, `my_flags` and `test_evaluation` actions (`api/feature_flag.py`).
`src/flags/validate.rs` adapts the flags API's validation (`products/feature_flags/backend/`:
`api/filters_schema.py`, `filters_validation.py`, `reserved_variant_keys.py`, `api/feature_flag.py`), the tag
names of `posthog/models/tag.py` and the operators of `posthog/models/property/property.py`: its rules, codes and
messages. `src/api/flags.rs` adapts the flags API (`products/feature_flags/backend/api/feature_flag.py`) and the
bulk tag endpoint (`posthog/api/tagged_item.py`): their fields, filters, actions and messages.
`src/surveys/` adapts PostHog's surveys (`products/surveys/backend/`, `rust/hypercache-server/src/api/surveys.rs`):
`validate.rs` the serializers' checks and messages and the question-id carry-over (`api/survey.py`), `html.rs` the
HTML allow list of survey texts (`nh3_clean_with_allow_list`), `public.rs` the payload the SDKs fetch
(`SurveyAPISerializer`) and the `/api/surveys` token rules, `results.rs` the stats, responses and per-question results
(`responses/{stats,fetch_rows,per_question_stats}.py`), and `api.rs` the viewset's routes, launch and stop rules, name
hint and filters.
`src/errors/issues.rs`, `src/errors/store.rs` and `src/errors/api.rs` adapt the error tracking API
(`products/error_tracking/backend/`): the issue, assignment, merge, split, bulk and fingerprint endpoints, their
validation and messages, the `resolved_until` and merge rules, the release an exception names, the search tokenizer,
the issue list's filters and orders, and `extract_release`.
`src/api/annotations.rs` and `tests/annotations.rs` adapt PostHog's annotations (`products/annotations/backend/`:
`models/annotation.py`, `presentation/serializers.py`, `presentation/views/annotation.py`, `logic/annotations.py`,
`tests/api/test_annotation.py`): the fields, scopes, filters, rules, messages and tests; `apps/app/src/lib/annotations.ts`
adapts the chart overlay's rules (`frontend/src/lib/components/AnnotationsOverlay/annotationsOverlayLogic.ts`).
`src/query/lifecycle.rs` and `src/query/stickiness.rs` adapt the lifecycle and stickiness runners
(`products/product_analytics/backend/hogql_queries/{lifecycle,stickiness}/`): their periods, statuses, counting,
answers and messages; `tests/lifecycle.rs` and `tests/stickiness.rs` port those runners' tests.
Nothing comes from
PostHog's `ee/` directory, which is not under this license.

```text
Copyright (c) 2020-2026 PostHog Inc.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Turso

`src/web.rs` (`real_text`, `decimal_digits`, `Dekker`) adapts how
[Turso](https://github.com/tursodatabase/turso) 0.8.4 turns a real into text (`core/numeric/mod.rs`,
after SQLite's `sqlite3FpDecode`), so a number stored in the web analytics tables reads as the
database's own `CAST` prints it.

```text
MIT License

Copyright 2024 the Turso authors

Permission is hereby granted, free of charge, to any person obtaining a copy of
this software and associated documentation files (the "Software"), to deal in
the Software without restriction, including without limitation the rights to
use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software is furnished to do so,
subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
```

## posthog-js

`src/errors/cycles.rs` adapts the stack parser of
[posthog-js](https://github.com/PostHog/posthog-js)'s `@posthog/core`
(`packages/core/src/error-tracking/parsers/index.ts`): how an exact repeated
frame cycle is folded into one copy, its partial copies dropped, and a
whole-cycle stack's rotation chosen.

```text
MIT License

Copyright (c) 2022 PostHog (part of Hiberly Inc)

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## shadcn/ui

`packages/ui/src/components/*.tsx` and `packages/ui/src/styles/globals.css`
were generated by the shadcn CLI (style `base-nova`) from the
[shadcn/ui](https://github.com/shadcn-ui/ui) registry, through Better-T-Stack.

```text
MIT License

Copyright (c) 2023 shadcn

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Geist

The dashboard bundles the Geist typeface ([vercel/geist-font](https://github.com/vercel/geist-font))
through `@fontsource-variable/geist`, under the SIL Open Font License 1.1.

```text
Copyright 2024 The Geist Project Authors (https://github.com/vercel/geist-font) Geist-Italic[wght].ttf: Copyright 2024 The Geist Project Authors (https://github.com/vercel/geist-font)

This Font Software is licensed under the SIL Open Font License, Version 1.1.
This license is copied below, and is also available with a FAQ at:
http://scripts.sil.org/OFL


-----------------------------------------------------------
SIL OPEN FONT LICENSE Version 1.1 - 26 February 2007
-----------------------------------------------------------

PREAMBLE
The goals of the Open Font License (OFL) are to stimulate worldwide
development of collaborative font projects, to support the font creation
efforts of academic and linguistic communities, and to provide a free and
open framework in which fonts may be shared and improved in partnership
with others.

The OFL allows the licensed fonts to be used, studied, modified and
redistributed freely as long as they are not sold by themselves. The
fonts, including any derivative works, can be bundled, embedded,
redistributed and/or sold with any software provided that any reserved
names are not used by derivative works. The fonts and derivatives,
however, cannot be released under any other type of license. The
requirement for fonts to remain under this license does not apply
to any document created using the fonts or their derivatives.

DEFINITIONS
"Font Software" refers to the set of files released by the Copyright
Holder(s) under this license and clearly marked as such. This may
include source files, build scripts and documentation.

"Reserved Font Name" refers to any names specified as such after the
copyright statement(s).

"Original Version" refers to the collection of Font Software components as
distributed by the Copyright Holder(s).

"Modified Version" refers to any derivative made by adding to, deleting,
or substituting -- in part or in whole -- any of the components of the
Original Version, by changing formats or by porting the Font Software to a
new environment.

"Author" refers to any designer, engineer, programmer, technical
writer or other person who contributed to the Font Software.

PERMISSION & CONDITIONS
Permission is hereby granted, free of charge, to any person obtaining
a copy of the Font Software, to use, study, copy, merge, embed, modify,
redistribute, and sell modified and unmodified copies of the Font
Software, subject to the following conditions:

1) Neither the Font Software nor any of its individual components,
in Original or Modified Versions, may be sold by itself.

2) Original or Modified Versions of the Font Software may be bundled,
redistributed and/or sold with any software, provided that each copy
contains the above copyright notice and this license. These can be
included either as stand-alone text files, human-readable headers or
in the appropriate machine-readable metadata fields within text or
binary files as long as those fields can be easily viewed by the user.

3) No Modified Version of the Font Software may use the Reserved Font
Name(s) unless explicit written permission is granted by the corresponding
Copyright Holder. This restriction only applies to the primary font name as
presented to the users.

4) The name(s) of the Copyright Holder(s) or the Author(s) of the Font
Software shall not be used to promote, endorse or advertise any
Modified Version, except to acknowledge the contribution(s) of the
Copyright Holder(s) and the Author(s) or with their explicit written
permission.

5) The Font Software, modified or unmodified, in part or in whole,
must be distributed entirely under this license, and must not be
distributed under any other license. The requirement for fonts to
remain under this license does not apply to any document created
using the Font Software.

TERMINATION
This license becomes null and void if any of the above conditions are
not met.

DISCLAIMER
THE FONT SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO ANY WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT
OF COPYRIGHT, PATENT, TRADEMARK, OR OTHER RIGHT. IN NO EVENT SHALL THE
COPYRIGHT HOLDER BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
INCLUDING ANY GENERAL, SPECIAL, INDIRECT, INCIDENTAL, OR CONSEQUENTIAL
DAMAGES, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF THE USE OR INABILITY TO USE THE FONT SOFTWARE OR FROM
OTHER DEALINGS IN THE FONT SOFTWARE.
```

## rrweb

The dashboard's replay player is [rrweb](https://github.com/rrweb-io/rrweb), in the prebuilt
copy posthog-js ships as `posthog-js/dist/rrweb.js`.

```text
MIT License

Copyright (c) 2018 Contributors (https://github.com/rrweb-io/rrweb/graphs/contributors) and SmartX Inc.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Tailwind CSS

The dashboard's stylesheet is built with [Tailwind CSS](https://github.com/tailwindlabs/tailwindcss)
and includes its base styles.

```text
MIT License

Copyright (c) Tailwind Labs, Inc.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## tw-animate-css

The dashboard's stylesheet includes the animations of
[tw-animate-css](https://github.com/Wombosvideo/tw-animate-css).

```text
MIT License

Copyright (c) 2025 Wombosvideo

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
