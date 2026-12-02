import 'package:posthog_flutter/posthog_flutter.dart';
import 'package:sentry_flutter/sentry_flutter.dart';

/// What the shop sends to Oxtrail, through posthog_flutter and sentry_flutter as any app would use them.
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

  /// Sentry's options for the shop, errors only; an empty [dsn] leaves Sentry off.
  static void sentryOptions(SentryFlutterOptions options, String dsn) {
    options
      ..dsn = dsn
      // No session updates, and no ANR or app hang reports from a slow emulator.
      ..enableAutoSessionTracking = false
      ..anrEnabled = false
      ..enableAppHangTracking = false;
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

  /// Always fails, as the payment provider is down; completes once PostHog and Sentry have the error.
  static Future<void> checkOut() async {
    try {
      _chargeCard();
    } on PaymentFailure catch (error, stackTrace) {
      await Future.wait([
        Posthog().captureException(error: error, stackTrace: stackTrace),
        Sentry.captureException(error, stackTrace: stackTrace),
      ]);
    }
  }

  static Future<void> signIn(String email) async {
    await Posthog().identify(userId: email, userProperties: {'email': email});
    await shareUser();
  }

  /// Makes Sentry's user PostHog's distinct ID, so both SDKs' reports count one user.
  static Future<void> shareUser() async {
    final id = await Posthog().getDistinctId();
    await Sentry.configureScope((scope) => scope.setUser(SentryUser(id: id)));
  }

  static Future<void> flush() => Posthog().flush();

  /// Stands for a payment provider that is down.
  static Never _chargeCard() => throw const PaymentFailure();
}

/// What the payment provider answers when it is down.
class PaymentFailure implements Exception {
  const PaymentFailure();

  @override
  String toString() => 'Payment provider unreachable';
}
