import { describe, expect, test } from "vite-plus/test";

import type { Survey, SurveyQuestion } from "@/lib/api";
import {
  bodyOf,
  changesOf,
  conditionsOf,
  draftOf,
  formOf,
  moveQuestion,
  newQuestion,
  npsSplit,
  numberOrText,
  placeOf,
  removeQuestion,
  retype,
  scaleValues,
  statusOf,
} from "@/lib/surveys";

function survey(changes: Partial<Survey> = {}): Survey {
  return {
    id: "s1",
    name: "Checkout",
    description: "",
    type: "popover",
    questions: [
      { id: "q0", type: "rating", question: "How was it?", display: "number", scale: 5 },
      { id: "q1", type: "open", question: "Why?" },
    ],
    conditions: null,
    appearance: { displayThankYouMessage: true },
    created_at: "2026-12-04T10:00:00.000Z",
    created_by: null,
    start_date: null,
    end_date: null,
    archived: false,
    responses_limit: null,
    enable_partial_responses: false,
    ...changes,
  };
}

const drafts = (...questions: SurveyQuestion[]) => questions.map(draftOf);
const texts = (list: { question: SurveyQuestion }[]) =>
  list.map((draft) => draft.question.question);

describe("statusOf", () => {
  test("draft, running, stopped and archived, as the server reads them", () => {
    expect(statusOf(survey())).toBe("draft");
    expect(statusOf(survey({ start_date: "2026-12-04T10:00:00.000Z" }))).toBe("running");
    expect(
      statusOf(
        survey({ start_date: "2026-12-04T10:00:00.000Z", end_date: "2026-12-04T11:00:00.000Z" }),
      ),
    ).toBe("stopped");
    expect(statusOf(survey({ archived: true, start_date: "2026-12-04T10:00:00.000Z" }))).toBe(
      "archived",
    );
  });
});

describe("the body a create sends", () => {
  test("a new survey: one open question, no conditions, no limit", () => {
    const form = formOf();
    form.name = "Checkout";
    form.questions[0].question.question = "What could be better?";
    expect(bodyOf(form)).toEqual({
      name: "Checkout",
      description: "",
      type: "popover",
      questions: [{ type: "open", question: "What could be better?" }],
      conditions: null,
      responses_limit: null,
      enable_partial_responses: false,
    });
  });

  test("numbers go as numbers; anything else as typed, for the server to refuse", () => {
    expect(numberOrText(" 12 ")).toBe(12);
    expect(numberOrText("1.5")).toBe(1.5);
    expect(numberOrText("ten")).toBe("ten");
    expect(numberOrText("   ")).toBeNull();
    const form = formOf();
    form.responsesLimit = "lots";
    form.waitDays = "0";
    expect(bodyOf(form).responses_limit).toBe("lots");
    expect(bodyOf(form).conditions).toEqual({ seenSurveyWaitPeriodInDays: 0 });
  });

  test("display conditions: URL with its match type, device types, wait period, events", () => {
    const form = formOf();
    form.url = " /checkout ";
    form.urlMatchType = "exact";
    form.deviceTypes = ["Mobile"];
    form.waitDays = "14";
    form.events = "add_to_cart\n\n  purchase \nadd_to_cart";
    form.repeatedActivation = true;
    expect(conditionsOf(form)).toEqual({
      url: "/checkout",
      urlMatchType: "exact",
      deviceTypes: ["Mobile"],
      seenSurveyWaitPeriodInDays: 14,
      events: { values: [{ name: "add_to_cart" }, { name: "purchase" }], repeatedActivation: true },
    });
  });

  test("conditions the editor doesn't show stay as stored; an event keeps its own fields", () => {
    const stored = survey({
      conditions: {
        selector: "#buy",
        url: "/old",
        urlMatchType: "regex",
        events: { values: [{ name: "purchase", propertyFilters: { plan: "pro" } }] },
      },
    });
    const form = formOf(stored);
    form.url = "";
    form.events = "purchase\nrefund";
    expect(conditionsOf(form, stored.conditions)).toEqual({
      selector: "#buy",
      events: {
        values: [{ name: "purchase", propertyFilters: { plan: "pro" } }, { name: "refund" }],
        repeatedActivation: false,
      },
    });
  });

  test("a widget is a tab with its label, over the stored appearance", () => {
    const form = formOf(survey());
    form.type = "widget";
    form.widgetLabel = "Tell us";
    expect(bodyOf(form, survey()).appearance).toEqual({
      displayThankYouMessage: true,
      widgetType: "tab",
      widgetLabel: "Tell us",
    });
    expect(bodyOf(formOf(survey()), survey())).not.toHaveProperty("appearance");
  });
});

describe("the body a change sends", () => {
  test("nothing changed sends nothing", () => {
    const stored = survey({ conditions: { url: "/a", urlMatchType: "icontains" } });
    expect(changesOf(formOf(stored), stored)).toEqual({});
  });

  test("only what changed: a running survey refuses its locked fields even unchanged", () => {
    const stored = survey({ start_date: "2026-12-04T10:00:00.000Z", responses_limit: 10 });
    const form = formOf(stored);
    form.name = "Checkout, again";
    form.responsesLimit = "";
    expect(changesOf(form, stored)).toEqual({ name: "Checkout, again", responses_limit: null });
  });

  test("questions go back whole, with their ids and the fields the editor doesn't show", () => {
    const stored = survey({
      questions: [
        {
          id: "q0",
          type: "single_choice",
          question: "Which?",
          choices: ["A", "B"],
          translations: { fr: { question: "Laquelle ?", choices: ["A", "B"] } },
        },
      ],
    });
    const form = formOf(stored);
    form.questions[0].question = { ...form.questions[0].question, choices: ["A", "B", "C"] };
    expect(changesOf(form, stored)).toEqual({
      questions: [
        {
          id: "q0",
          type: "single_choice",
          question: "Which?",
          choices: ["A", "B", "C"],
          translations: { fr: { question: "Laquelle ?", choices: ["A", "B"] } },
        },
      ],
    });
  });
});

describe("question types", () => {
  test("a new rating shows numbers 1 to 5", () => {
    expect(newQuestion("rating")).toMatchObject({ display: "number", scale: 5 });
  });

  test("a new type keeps the id, text, description and optional, and starts its own fields anew", () => {
    const rating: SurveyQuestion = {
      id: "q0",
      type: "rating",
      question: "How?",
      description: "Be honest",
      optional: true,
      display: "emoji",
      scale: 3,
      branching: { type: "response_based", responseValues: { "1": "end" } },
    };
    expect(retype(rating, "single_choice")).toEqual({
      id: "q0",
      type: "single_choice",
      question: "How?",
      description: "Be honest",
      optional: true,
      choices: ["", ""],
    });
    expect(retype(rating, "rating")).toBe(rating);
  });

  test("a rating offers 0 to 10 at NPS scale, else 1 to its scale", () => {
    expect(scaleValues({ scale: 10, display: "number" })).toEqual([
      "0",
      "1",
      "2",
      "3",
      "4",
      "5",
      "6",
      "7",
      "8",
      "9",
      "10",
    ]);
    expect(scaleValues({ scale: 3, display: "emoji" })).toEqual(["1", "2", "3"]);
  });
});

describe("reordering questions", () => {
  const four = () =>
    drafts(
      { type: "open", question: "A", branching: { type: "specific_question", index: 3 } },
      { type: "open", question: "B" },
      {
        type: "single_choice",
        question: "C",
        choices: ["x", "y"],
        branching: { type: "response_based", responseValues: { x: 0, y: "end" } },
      },
      { type: "open", question: "D" },
    );

  test("a move keeps the questions' keys and points branching at the same questions", () => {
    const before = four();
    const after = moveQuestion(before, 3, 1);
    expect(texts(after)).toEqual(["A", "D", "B", "C"]);
    expect(after.map((draft) => draft.key)).toEqual([0, 3, 1, 2].map((at) => before[at].key));
    expect(after[0].question.branching).toEqual({ type: "specific_question", index: 1 });
    expect(after[3].question.branching).toEqual({
      type: "response_based",
      responseValues: { x: 0, y: "end" },
    });
    const up = moveQuestion(after, 1, 0);
    expect(texts(up)).toEqual(["D", "A", "B", "C"]);
    expect(up[1].question.branching).toEqual({ type: "specific_question", index: 0 });
    expect(up[3].question.branching?.responseValues).toEqual({ x: 1, y: "end" });
  });

  test("a move past either end changes nothing", () => {
    const list = four();
    expect(moveQuestion(list, 0, -1)).toBe(list);
    expect(moveQuestion(list, 3, 4)).toBe(list);
  });

  test("a removed question's rules go, as PostHog's editor drops them", () => {
    const removed = removeQuestion(four(), 3);
    expect(texts(removed)).toEqual(["A", "B", "C"]);
    expect(removed[0].question).not.toHaveProperty("branching");
    const first = removeQuestion(four(), 0);
    expect(first[1].question.branching).toEqual({
      type: "response_based",
      responseValues: { y: "end" },
    });
  });
});

describe("where a refusal shows", () => {
  test("by its attr, a question by the number its message starts with", () => {
    expect(placeOf("name", "This field may not be blank.")).toEqual({ field: "name" });
    expect(
      placeOf(
        "questions",
        "Question 2: Link must be a URL with one of these schemes: [https, mailto]",
      ),
    ).toEqual({ field: "questions", question: 1 });
    expect(placeOf("questions", "Question text is required")).toEqual({
      field: "questions",
      question: undefined,
    });
    expect(
      placeOf(
        "conditions",
        "seenSurveyWaitPeriodInDays must be a whole number of days, at least 1.",
      ),
    ).toEqual({ field: "conditions", condition: "wait" });
    expect(placeOf("conditions", "urlMatchType must be one of regex")).toEqual({
      field: "conditions",
      condition: "url",
    });
    expect(placeOf("questions.3", "Question 4: a question must be an object.")).toEqual({
      field: "questions",
      question: 3,
    });
    expect(placeOf("conditions.urlMatchType", "urlMatchType must be one of regex")).toEqual({
      field: "conditions",
      condition: "url",
    });
    expect(placeOf("conditions.seenSurveyWaitPeriodInDays", "at least 1.")).toEqual({
      field: "conditions",
      condition: "wait",
    });
    expect(placeOf("conditions.actions", "Oxtrail has no actions")).toEqual({
      field: "conditions",
      condition: undefined,
    });
    expect(placeOf(undefined, "Cannot launch an archived survey.")).toEqual({ field: "form" });
    expect(placeOf("appearance", "Appearance must be an object")).toEqual({ field: "form" });
  });
});

describe("npsSplit", () => {
  test("0 to 6 detract, 7 and 8 are passive, 9 and 10 promote", () => {
    expect(npsSplit({ "0": 1, "6": 2, "7": 3, "8": 1, "9": 4, "10": 5, "11": 9, x: 1 })).toEqual({
      detractors: 3,
      passives: 4,
      promoters: 9,
    });
  });
});
