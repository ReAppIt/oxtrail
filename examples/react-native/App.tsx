import PostHog, { PostHogProvider, usePostHog } from "posthog-react-native";
import { useEffect, useState } from "react";
import { Button, Keyboard, KeyboardAvoidingView, StyleSheet, Text, TextInput } from "react-native";

import {
  addToCart,
  checkOut,
  linkLoyaltyCard,
  loadFlags,
  reportFlags,
  shopForCompany,
  signIn,
  signOut,
  viewCart,
} from "./src/shop";

/** The shop; with `flagsUser` (EXPO_PUBLIC_FLAGS_USER) it reads tests/e2e/flags.ts' flags as that user at launch. */
export default function App({ client, flagsUser }: { client: PostHog; flagsUser?: string }) {
  return (
    <PostHogProvider client={client}>
      <Shop flagsUser={flagsUser} />
    </PostHogProvider>
  );
}

function Shop({ flagsUser }: { flagsUser?: string }) {
  const posthog = usePostHog();
  const [cart, setCart] = useState(0);
  const [status, setStatus] = useState("");
  const [email, setEmail] = useState("");
  const [user, setUser] = useState<string>();
  const [flags, setFlags] = useState("");

  // maestro/flags.yaml waits for "Flags read.".
  useEffect(() => {
    if (!flagsUser) return;
    void loadFlags(posthog, flagsUser).then(() => {
      reportFlags(posthog);
      setFlags("Flags read.");
    });
  }, [posthog, flagsUser]);

  // Android 15 draws apps under the system bars and the keyboard: centred and lifted, the shop stays clear.
  return (
    <KeyboardAvoidingView behavior="padding" style={styles.screen}>
      {flags ? <Text>{flags}</Text> : null}
      <Text style={styles.title}>Example shop</Text>
      <Text>Oxtrail mug, 12 €</Text>
      <Button
        testID="add-to-cart"
        title="Add to cart"
        onPress={() => {
          setCart((count) => count + 1);
          addToCart(posthog);
        }}
      />
      <Text accessibilityLiveRegion="polite">
        {cart === 0 ? "Your cart is empty." : `${cart} in your cart.`}
      </Text>
      <Button
        testID="view-cart"
        title="View cart"
        onPress={() => {
          viewCart(posthog);
          setStatus("Viewing your cart.");
        }}
      />
      <Button
        testID="check-out"
        title="Check out"
        onPress={() => {
          checkOut(posthog);
          setStatus("The payment failed: it was reported.");
        }}
      />
      {status ? <Text accessibilityLiveRegion="polite">{status}</Text> : null}
      {user ? (
        <>
          <Text>Signed in as {user}.</Text>
          <Button
            testID="link-card"
            title="Link loyalty card"
            onPress={() => {
              linkLoyaltyCard(posthog, user);
              setStatus("Loyalty card linked.");
            }}
          />
          <Button
            testID="shop-for-company"
            title="Shop for a company"
            onPress={() => {
              shopForCompany(posthog);
              setStatus("Shopping for Oxtrail.");
            }}
          />
          <Button
            testID="sign-out"
            title="Sign out"
            onPress={() => {
              void signOut(posthog).then(() => {
                setUser(undefined);
                setEmail("");
                setStatus("Signed out.");
              });
            }}
          />
        </>
      ) : (
        <>
          <Text nativeID="email-label">Email</Text>
          <TextInput
            accessibilityLabelledBy="email-label"
            autoCapitalize="none"
            inputMode="email"
            onChangeText={setEmail}
            style={styles.input}
            testID="email"
            value={email}
          />
          <Button
            testID="sign-in"
            title="Sign in"
            onPress={() => {
              const trimmed = email.trim();
              if (!trimmed) return;
              signIn(posthog, trimmed);
              Keyboard.dismiss();
              setUser(trimmed);
            }}
          />
        </>
      )}
    </KeyboardAvoidingView>
  );
}

const styles = StyleSheet.create({
  screen: { flex: 1, gap: 12, justifyContent: "center", padding: 24 },
  title: { fontSize: 24, fontWeight: "600" },
  input: { borderColor: "#888", borderRadius: 4, borderWidth: 1, padding: 8 },
});
