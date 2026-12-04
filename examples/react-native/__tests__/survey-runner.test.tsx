import { connect } from "../src/shop";

const host = process.env.OXTRAIL_HOST;
const token = process.env.OXTRAIL_TOKEN;
const surveyId = process.env.SURVEY_ID;

/** posthog-react-native in Node: the survey SURVEY_ID, launched, comes with the remote config of OXTRAIL_HOST. */
(host && token && surveyId ? test : test.skip)(
  "a launched survey, from the remote config",
  async () => {
    const client = connect(host!, token!);
    const deadline = Date.now() + 30_000;
    let surveys = await client.getSurveys();
    while (!surveys.some((survey) => survey.id === surveyId) && Date.now() < deadline) {
      await new Promise((settle) => setTimeout(settle, 250));
      surveys = await client.getSurveys();
    }
    expect(surveys.find((survey) => survey.id === surveyId)).toMatchObject({
      type: "popover",
      start_date: expect.any(String),
      questions: [
        { type: "rating", display: "number", scale: 5, question: "How was it?" },
        { type: "open", question: "What should we change?" },
      ],
    });
    await client.shutdown();
  },
  60_000,
);
