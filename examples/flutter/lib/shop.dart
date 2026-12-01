import 'package:posthog_flutter/posthog_flutter.dart';

/// What the shop sends to Oxtrail, through posthog_flutter as any app would use it.
class Shop {
  static Future<void> start({required String host, required String token}) {
    final config = PostHogConfig(token)
      ..host = host
      ..flushAt = 1
      ..flushInterval = const Duration(seconds: 1);
    return Posthog().setup(config);
  }

  static Future<void> addToCart() => Posthog().capture(
    eventName: 'add_to_cart',
    properties: {'product': 'Oxtrail mug', 'price': 12},
  );

  static Future<void> signIn(String email) =>
      Posthog().identify(userId: email, userProperties: {'email': email});

  static Future<void> flush() => Posthog().flush();
}
