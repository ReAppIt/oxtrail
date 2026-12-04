import 'package:posthog_flutter/posthog_flutter.dart';
import 'package:sentry_flutter/sentry_flutter.dart';

/// What the shop sends to Oxtrail, through posthog_flutter and sentry_flutter as any app would use them.
class Shop {
  static var _run = '';

  /// Every event carries `shop_run` = [run]. With `replay`, the app records screenshots when the project's
  /// remote config asks it to (Android and iOS only; the app must sit under a [PostHogWidget]).
  static Future<void> start({
    required String host,
    required String token,
    required String run,
    bool replay = false,
  }) async {
    final config = PostHogConfig(token)
      ..host = host
      ..flushAt = 1
      ..flushInterval = const Duration(seconds: 1)
      ..sessionReplay = replay;
    config.sessionReplayConfig.maskAllTexts = false;
    config.logsConfig
      ..serviceName = 'flutter-shop'
      ..flushAt = 1;
    await Posthog().setup(config);
    _run = run;
    await Posthog().register('shop_run', run);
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

  /// A property of every JSON type but null, which posthog_flutter's `Map<String, Object>` can't hold.
  /// The log goes out on Android and iOS; posthog_flutter's Dart client drops it.
  static Future<void> addToCart() async {
    await Posthog().capture(
      eventName: 'add_to_cart',
      properties: {
        'product': 'Oxtrail mug',
        'price': 12,
        'weight_kg': 0.5,
        'in_stock': true,
        'colours': ['orange', 'black'],
        'size': {'height_cm': 9.5, 'handle': true},
      },
    );
    await Posthog().captureLog(
      body: 'Added to cart',
      attributes: {'product': 'Oxtrail mug'},
    );
  }

  static Future<void> viewCart() => Posthog().screen(screenName: 'Cart');

  /// Always fails, as the payment provider is down; completes once PostHog and Sentry have the error.
  static Future<void> checkOut() async {
    try {
      _chargeCard();
    } on PaymentFailure catch (error, stackTrace) {
      await Future.wait([
        Posthog().captureException(error: error, stackTrace: stackTrace),
        Sentry.captureException(error, stackTrace: stackTrace),
        Posthog().captureLog(
          body: 'Payment failed',
          level: PostHogLogSeverity.error,
          attributes: {'reason': '$error'},
        ),
      ]);
    }
  }

  static Future<void> signIn(String email) async {
    await Posthog().identify(
      userId: email,
      userProperties: {'email': email, 'plan': 'pro'},
      userPropertiesSetOnce: {'signup_platform': 'flutter'},
    );
    await Posthog().register('signed_in', true);
    await shareUser();
  }

  /// Signs [userId] in on the pro plan, as [signIn] does; completes once posthog_flutter has their flags.
  static Future<void> loadFlags(String userId) async {
    await Posthog().identify(userId: userId, userProperties: {'plan': 'pro'});
    await Posthog().reloadFeatureFlags();
  }

  /// Reports the flags tests/e2e/flags.ts makes as `flags_read`: new-checkout's state and payload, button-color's variant.
  static Future<void> reportFlags() async {
    final rollout = await Posthog().getFeatureFlagResult('new-checkout');
    final variant = await Posthog().getFeatureFlagResult('button-color');
    await Posthog().capture(
      eventName: 'flags_read',
      properties: {
        'rollout': rollout?.enabled ?? false,
        'variant': ?variant?.variant,
        'payload': ?rollout?.payload,
      },
    );
  }

  static Future<void> linkLoyaltyCard(String email) =>
      Posthog().alias(alias: 'loyalty-$email');

  static Future<void> shopForCompany() => Posthog().group(
    groupType: 'company',
    groupKey: 'oxtrail',
    groupProperties: {'name': 'Oxtrail', 'plan': 'enterprise', 'seats': 12},
  );

  /// `reset` forgets the person, the group and the super properties: the run's tag goes back on.
  static Future<void> signOut() async {
    await Posthog().unregister('signed_in');
    await Posthog().captureLog(
      body: 'Signed out',
      level: PostHogLogSeverity.warn,
    );
    await Posthog().reset();
    await Posthog().register('shop_run', _run);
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
