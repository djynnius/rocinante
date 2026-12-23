---
name: decisions
description: "Make decisions through fred, Rocinante's decider, with the `decide` tool: any mix of multiple-choice, pick-several, score (a level on a scale), true/false, yes/no, number and short-answer questions in one call, on the decision model the user configured: a native decision model (a local decision GGUF such as Julia-1 or kev, run inside Rocinante, a System One API such as TypeSafe's jev, OpenJev, Ollama or NVIDIA's, or Google's Gemini Decision 2) or any chat model. Use whenever the user asks Rocinante to make, take or help with decisions: choose between options, pick one or several, rate or score something, answer yes/no or true/false questions, set a value, or says decide, choose, pick, rate, or which should I."
---

# Decisions

fred makes the decisions. You collect the questions, call `decide` once, and report what comes back. Never answer the questions yourself.

1. **Collect every open decision** in the user's request: one question per decision. Give each a type from this table.

| The decision | `type` | Also needs |
|---|---|---|
| exactly one of several options | `choice` | `options` (2 or more) |
| one or more of several options | `multi` | `options` (2 or more) |
| a level on a scale (how urgent, how severe, how good) | `score` | `options`: the levels, LOWEST FIRST (2 to 10) |
| a statement that is true or false | `true_false` | nothing |
| a yes or no question | `yes_no` | nothing |
| a number | `number` | `min` and `max` (whole numbers at most 9 apart work on every model) |
| a short free answer (a name, a word) | `text` | nothing |

2. **Write the context.** fred cannot see this conversation or the files. Put every fact he needs in `context`: the goal, the constraints, the numbers, and what is already decided. Keep it under 15 lines. If a fact is in a file, read the file first and copy the lines that matter.

3. **Call `decide` ONCE with ALL the questions.** Do not split them yourself: the tool sends them to the decision model in payloads it can handle (16 questions at a time, or the user's `[decisions] batch_size`). Copy this and replace every FILL_IN; drop the lines you don't need:

```json
{"questions": [
  {"question": "FILL_IN which one?", "type": "choice", "options": ["FILL_IN", "FILL_IN"]},
  {"question": "FILL_IN which ones?", "type": "multi", "options": ["FILL_IN", "FILL_IN", "FILL_IN"]},
  {"question": "FILL_IN how urgent?", "type": "score", "options": ["FILL_IN lowest", "FILL_IN middle", "FILL_IN highest"]},
  {"question": "FILL_IN a statement.", "type": "true_false"},
  {"question": "FILL_IN a yes or no question?", "type": "yes_no"},
  {"question": "FILL_IN how many?", "type": "number", "min": 1, "max": 5},
  {"question": "FILL_IN what name?", "type": "text"}
 ],
 "context": "FILL_IN the facts fred needs"}
```

4. **Leave `model` out.** The tool uses the user's decision model (`[decisions] model` in the config: a local decision GGUF, a System One model such as `typesafe/jev-latest`, or a chat model), or the session's model when none is set. Add `"model": "FILL_IN"` ONLY when the user names a model for these decisions, for example "decide this with jev" → `"model": "jev"`.

5. **Report** the result as it came back: one line per question with its answer, and the model the decisions came from (the result's first line names it).
   - From a chat model, each answer has fred's reason in brackets.
   - From a decision model, each answer has how sure the model was: `confidence 0.82` (0 = a guess, 1 = certain), `P(yes) 0.91` (the chance of yes), or one chance per option for `multi`. Give the user those numbers.

6. **LOW CONFIDENCE lines.** The model was unsure. Say so next to that answer and give its numbers. Ask whether to add facts to the context and decide again.

7. **NO DECISION lines.** Tell the user which questions got no decision and the reason the line gives. A decision model cannot answer `text` questions or a `number` without a small range: offer to ask a chat model for those (call `decide` again with only those questions and `"model"` set to the chat model the user picks).

## Rules
- Never answer a question yourself, never change an answer, and never ask again about a question that was decided.
- One `decide` call for all the questions. Never one call per question.
- Every `choice`, `multi` and `score` question lists ALL its options: nothing that is not listed can be picked.
- `score` options go lowest first: `["low", "medium", "high"]`, never `["high", "medium", "low"]`.
- If there is no `decide` tool, or it says fred is not aboard, tell the user: "fred is not available (the built-in crew is off); I can decide these myself if you want." Then wait for the answer.
- If `decide` returns an error about the model, show the user the error and the config key it names. Do not retry on another model unless the user names one.
