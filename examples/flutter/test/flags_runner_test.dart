import 'dart:convert';
import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:oxtrail_shop/shop.dart';
import 'package:posthog_flutter/posthog_flutter.dart';
import 'package:posthog_flutter/posthog_flutter_dart.dart';

/// Reads the flags tests/e2e/flags.ts makes, as DISTINCT_ID, from OXTRAIL_HOST with OXTRAIL_TOKEN, through the
/// Dart client posthog_flutter runs on Linux and Windows, and reports them as `flags_read`.
void main() {
  // As testWidgets would: the binding first, so the override below outlives the one it installs.
  TestWidgetsFlutterBinding.ensureInitialized();
  final env = Platform.environment;
  final host = env['OXTRAIL_HOST'] ?? '';
  final token = env['OXTRAIL_TOKEN'] ?? '';
  final user = env['DISTINCT_ID'] ?? '';

  setUpAll(() {
    // flutter_test answers every HTTP request with 400; this test talks to Oxtrail.
    HttpOverrides.global = null;
    PosthogFlutterDart.registerWith();
  });

  test(
    'the flags, read as one user and reported',
    () async {
      await Shop.start(host: host, token: token, run: 'flags');
      await Shop.loadFlags(user);
      await Shop.reportFlags();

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
              'posthog_flutter hasn\'t delivered flags_read within 2 minutes: $report',
            );
          }
        }
        await Future<void>.delayed(const Duration(seconds: 1));
      }
      await Posthog().close();
    },
    skip: host.isEmpty || token.isEmpty || user.isEmpty,
    timeout: const Timeout(Duration(minutes: 3)),
  );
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
