import 'dart:convert';
import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:oxtrail_shop/main.dart';
import 'package:oxtrail_shop/shop.dart';
import 'package:posthog_flutter/posthog_flutter.dart';
import 'package:posthog_flutter/posthog_flutter_dart.dart';
import 'package:sentry_flutter/sentry_flutter.dart';

/// Taps through the shop headless (`flutter test`, no device) as maestro/shop.yaml does on a device,
/// sending to OXTRAIL_HOST with OXTRAIL_TOKEN, tagged with RUN_ID, through the Dart client posthog_flutter
/// runs on Linux and Windows, and to SENTRY_DSN through the Dart SDK sentry_flutter is built on.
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
    // Tall enough for every button without scrolling, as on a phone.
    tester.view.physicalSize = const Size(1200, 2400);
    tester.view.devicePixelRatio = 2;
    addTearDown(tester.view.reset);
    await tester.runAsync(() async {
      await Shop.start(host: host, token: token, run: run);
      // SentryFlutter.init needs Sentry's native SDK, which flutter_test doesn't load.
      await Sentry.init((options) => options.dsn = dsn);
      await Shop.shareUser();
    });
    await tester.pumpWidget(const ShopApp());

    // Taps in the real zone, so the buttons call the SDKs as they would in the app, a person's pace apart.
    Future<void> tap(String label) async {
      await tester.runAsync(() async {
        await tester.tap(find.text(label));
        await Future<void>.delayed(const Duration(milliseconds: 300));
      });
      await tester.pump();
    }

    Future<void> waitFor(String text) async {
      final found = find.text(text);
      for (var i = 0; i < 100 && found.evaluate().isEmpty; i++) {
        await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 100)),
        );
        await tester.pump();
      }
      expect(found, findsOneWidget);
    }

    await tap('Add to cart');
    await tap('View cart');
    await tap('Check out');
    await waitFor('The payment failed: it was reported.');
    await tester.enterText(find.widgetWithText(TextField, 'Email'), email);
    await tap('Sign in');
    await waitFor('Signed in as $email.');
    await tap('Link loyalty card');
    await tap('Shop for a company');
    await tap('Add to cart');
    await tap('Sign out');
    await waitFor('Signed out.');
    await tap('Add to cart');
    await waitFor('3 in your cart.');

    await tester.runAsync(() async {
      // posthog_flutter says nothing when its queue is sent: the e2e proxy at OXTRAIL_DELIVERED says what Oxtrail accepted.
      final delivered = env['OXTRAIL_DELIVERED'];
      final deadline = DateTime.now().add(const Duration(minutes: 2));
      // Without the proxy nothing can confirm delivery: five flushes, a second apart.
      for (var i = 0; delivered != null || i < 5; i++) {
        await Shop.flush();
        if (delivered != null) {
          final report = await _ask(Uri.parse(delivered));
          if (report == 'delivered') break;
          if (DateTime.now().isAfter(deadline)) {
            fail(
              'posthog_flutter hasn\'t delivered the shop within 2 minutes: $report',
            );
          }
        }
        await Future<void>.delayed(const Duration(seconds: 1));
      }
      await Posthog().close();
      await Sentry.close();
    });
  }, skip: host.isEmpty || token.isEmpty);
}

/// The body [url] answers, or why there is none.
Future<String> _ask(Uri url) async {
  final client = HttpClient();
  try {
    final response = await (await client.getUrl(url)).close();
    return await response.transform(utf8.decoder).join();
  } catch (error) {
    return 'no answer from $url: $error';
  } finally {
    client.close();
  }
}
