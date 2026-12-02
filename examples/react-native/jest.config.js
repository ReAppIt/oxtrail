// Expo swaps in its native fetch, a stub under Jest; this keeps Node's, so the runner reaches Oxtrail.
process.env.EXPO_PUBLIC_USE_RN_FETCH = "1";

module.exports = {
  preset: "jest-expo",
  // pnpm keeps packages under node_modules/.pnpm; React Native's and Expo's still need compiling.
  transformIgnorePatterns: [
    "node_modules/(?!\\.pnpm|((jest-)?react-native|@react-native(-community)?)|expo(nent)?|@expo(nent)?/.*|posthog-react-native|@posthog/.*|@sentry/.*)",
  ],
};
