import PostHog, { PostHogProvider, usePostHog } from "posthog-react-native";
import { useState } from "react";
import { Button, StyleSheet, Text, TextInput, View } from "react-native";

import { addToCart, signIn } from "./src/shop";

export default function App({ client }: { client: PostHog }) {
  return (
    <PostHogProvider client={client}>
      <Shop />
    </PostHogProvider>
  );
}

function Shop() {
  const posthog = usePostHog();
  const [cart, setCart] = useState(0);
  const [email, setEmail] = useState("");
  const [user, setUser] = useState<string>();

  return (
    <View style={styles.screen}>
      <Text style={styles.title}>Example shop</Text>
      <Text>Oxtrail mug, 12 €</Text>
      <Button
        title="Add to cart"
        onPress={() => {
          setCart((count) => count + 1);
          addToCart(posthog);
        }}
      />
      <Text accessibilityLiveRegion="polite">
        {cart === 0 ? "Your cart is empty." : `${cart} in your cart.`}
      </Text>
      {user ? (
        <Text>Signed in as {user}.</Text>
      ) : (
        <>
          <Text nativeID="email-label">Email</Text>
          <TextInput
            accessibilityLabelledBy="email-label"
            autoCapitalize="none"
            inputMode="email"
            onChangeText={setEmail}
            style={styles.input}
            value={email}
          />
          <Button
            title="Sign in"
            onPress={() => {
              const trimmed = email.trim();
              if (!trimmed) return;
              signIn(posthog, trimmed);
              setUser(trimmed);
            }}
          />
        </>
      )}
    </View>
  );
}

const styles = StyleSheet.create({
  screen: { flex: 1, gap: 12, justifyContent: "center", padding: 24 },
  title: { fontSize: 24, fontWeight: "600" },
  input: { borderColor: "#888", borderRadius: 4, borderWidth: 1, padding: 8 },
});
