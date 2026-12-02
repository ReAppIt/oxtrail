import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:oxtrail_shop/main.dart';
import 'package:oxtrail_shop/shop.dart';
import 'package:posthog_flutter/posthog_flutter.dart';
import 'package:posthog_flutter/posthog_flutter_dart.dart';
import 'package:sentry_flutter/sentry_flutter.dart';

/// Taps through the shop headless (`flutter test`, no device), sending to OXTRAIL_HOST with
/// OXTRAIL_TOKEN through the Dart client posthog_flutter runs on Linux and Windows, and to
/// SENTRY_DSN through the Dart SDK sentry_flutter is built on.
void main() {
  final env = Platform.environment;
  final host = env['OXTRAIL_HOST'] ?? '';
  final token = env['OXTRAIL_TOKEN'] ?? '';
  final dsn = env['SENTRY_DSN'] ?? '';
  final run =
      env['RUN_ID'] ?? DateTime.now().millisecondsSinceEpoch.toRadixString(36);
  final email = 'flutter-$run@example.com';

  // Outside testWidgets' fake async zone, where the client's own futures would never complete.
  setUpAll(() {
    // flutter_test answers every HTTP request with 400; this test talks to Oxtrail.
    HttpOverrides.global = null;
    PosthogFlutterDart.registerWith();
  });

  testWidgets('the shop, tapped through', (tester) async {
    await tester.runAsync(() async {
      await Shop.start(host: host, token: token);
      // SentryFlutter.init needs Sentry's native SDK, which flutter_test doesn't load.
      await Sentry.init((options) => options.dsn = dsn);
      await Shop.shareUser();
    });
    await tester.pumpWidget(const ShopApp());
    await tester.enterText(find.widgetWithText(TextField, 'Email'), email);

    // Taps in the real zone too, so the buttons call the SDKs as they would in the app.
    await tester.runAsync(() async {
      await tester.tap(find.text('Add to cart'));
      await tester.tap(find.text('Check out'));
    });
    final failed = find.text('The payment failed: it was reported.');
    for (var i = 0; i < 100 && failed.evaluate().isEmpty; i++) {
      await tester.runAsync(
        () => Future<void>.delayed(const Duration(milliseconds: 100)),
      );
      await tester.pump();
    }
    expect(failed, findsOneWidget);

    await tester.runAsync(() async {
      await tester.tap(find.text('Sign in'));
      await Shop.flush();
      await Posthog().close();
      await Sentry.close();
    });
    await tester.pump();
    expect(find.text('Signed in as $email.'), findsOneWidget);
  }, skip: host.isEmpty || token.isEmpty);
}
