import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:oxtrail_shop/main.dart';
import 'package:oxtrail_shop/shop.dart';
import 'package:posthog_flutter/posthog_flutter.dart';
import 'package:posthog_flutter/posthog_flutter_dart.dart';

/// Taps through the shop headless (`flutter test`, no device), sending to OXTRAIL_HOST with
/// OXTRAIL_TOKEN through the Dart client posthog_flutter runs on Linux and Windows.
void main() {
  final env = Platform.environment;
  final host = env['OXTRAIL_HOST'] ?? '';
  final token = env['OXTRAIL_TOKEN'] ?? '';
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
    await tester.runAsync(() => Shop.start(host: host, token: token));
    await tester.pumpWidget(const ShopApp());
    await tester.enterText(find.widgetWithText(TextField, 'Email'), email);

    // Taps in the real zone too, so the buttons call the SDK as they would in the app.
    await tester.runAsync(() async {
      await tester.tap(find.text('Add to cart'));
      await tester.tap(find.text('Sign in'));
      await Shop.flush();
      await Posthog().close();
    });
    await tester.pump();
    expect(find.text('Signed in as $email.'), findsOneWidget);
  }, skip: host.isEmpty || token.isEmpty);
}
