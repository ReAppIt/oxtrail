import { beforeEach, describe, expect, test } from "vite-plus/test";

import {
  namesSurveyAnswers,
  propertyName,
  rememberQuestionLabels,
  wantsQuestionLabels,
} from "@/lib/property-names";

const LABELS = [
  {
    question_id: "q-open",
    question_index: 0,
    question_text: "What stopped you?",
    survey_id: "s1",
    survey_name: "Checkout",
  },
];

describe("property names", () => {
  beforeEach(() => rememberQuestionLabels("", [], 0));

  test("a survey answer reads as its question and survey; any other name stays", () => {
    rememberQuestionLabels("1", LABELS, 1_000);
    expect(propertyName("$survey_response_q-open")).toBe("What stopped you? (survey: Checkout)");
    expect(propertyName("$survey_response_q-gone")).toBe("$survey_response_q-gone");
    expect(propertyName("$survey_response")).toBe("$survey_response");
    expect(propertyName("$browser")).toBe("$browser");
  });

  test("labels are replaced whole, so a deleted survey's questions lose theirs", () => {
    rememberQuestionLabels("1", LABELS, 1_000);
    rememberQuestionLabels("1", [], 2_000);
    expect(propertyName("$survey_response_q-open")).toBe("$survey_response_q-open");
  });

  test("names ask for labels when an answer has none, at most every 30 s per project", () => {
    expect(namesSurveyAnswers(["$browser"])).toBe(false);
    expect(namesSurveyAnswers(["$browser", "$survey_response_q-open"])).toBe(true);
    expect(wantsQuestionLabels("1", ["$browser"], 0)).toBe(false);
    expect(wantsQuestionLabels("1", ["$survey_response_q-open"], 0)).toBe(true);
    rememberQuestionLabels("1", LABELS, 1_000);
    expect(wantsQuestionLabels("1", ["$survey_response_q-new"], 30_999)).toBe(false);
    expect(wantsQuestionLabels("1", ["$survey_response_q-new"], 31_000)).toBe(true);
    expect(wantsQuestionLabels("1", ["$survey_response_q-open"], 31_000)).toBe(false);
    expect(wantsQuestionLabels("2", ["$survey_response_q-open"], 1_000)).toBe(true);
  });
});
