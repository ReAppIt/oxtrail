import 'package:posthog_flutter/posthog_flutter.dart';

/// What the shop sends to Oxtrail, through posthog_flutter as any app would use it.
class Shop {
  /// With `replay`, the app records screenshots when the project's remote config asks it to
  /// (Android and iOS only; the app must sit under a [PostHogWidget]).
  static Future<void> start({
    required String host,
    required String token,
    bool replay = false,
  }) {
    final config = PostHogConfig(token)
      ..host = host
      ..flushAt = 1
      ..flushInterval = const Duration(seconds: 1)
      ..sessionReplay = replay;
    config.sessionReplayConfig.maskAllTexts = false;
    config.logsConfig
      ..serviceName = 'flutter-shop'
      ..flushAt = 1;
    return Posthog().setup(config);
  }

  /// The log goes out on Android and iOS; posthog_flutter's Dart client drops it.
  static Future<void> addToCart() async {
    await Posthog().capture(
      eventName: 'add_to_cart',
      properties: {'product': 'Oxtrail mug', 'price': 12},
    );
    await Posthog().captureLog(
      body: 'Added to cart',
      attributes: {'product': 'Oxtrail mug'},
    );
  }

  static Future<void> signIn(String email) =>
      Posthog().identify(userId: email, userProperties: {'email': email});

  static Future<void> flush() => Posthog().flush();
}
