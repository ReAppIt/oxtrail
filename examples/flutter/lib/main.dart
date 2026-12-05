import 'dart:async';

import 'package:material_ui/material_ui.dart';
import 'package:posthog_flutter/posthog_flutter.dart';
import 'package:sentry_flutter/sentry_flutter.dart';

import 'shop.dart';

// `flutter run --dart-define=OXTRAIL_HOST=… --dart-define=OXTRAIL_TOKEN=phc_… --dart-define=SENTRY_DSN=… --dart-define=RUN_ID=…` points the app at your server.
// `--dart-define=FLAGS_USER=…` makes it read tests/e2e/flags.ts' flags as that user at launch.
const _host = String.fromEnvironment(
  'OXTRAIL_HOST',
  defaultValue: 'http://localhost:8000',
);
const _token = String.fromEnvironment('OXTRAIL_TOKEN');
const _sentryDsn = String.fromEnvironment('SENTRY_DSN');
const _run = String.fromEnvironment('RUN_ID', defaultValue: 'manual');
const _flagsUser = String.fromEnvironment('FLAGS_USER');

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  await Shop.start(host: _host, token: _token, run: _run, replay: true);
  await SentryFlutter.init(
    (options) => Shop.sentryOptions(options, _sentryDsn),
  );
  await Shop.shareUser();
  runApp(const PostHogWidget(child: ShopApp()));
}

class ShopApp extends StatelessWidget {
  const ShopApp({super.key});

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: 'Example shop',
      theme: ThemeData(colorSchemeSeed: const Color(0xFFC2410C)),
      home: const ShopPage(),
    );
  }
}

class ShopPage extends StatefulWidget {
  const ShopPage({super.key});

  @override
  State<ShopPage> createState() => _ShopPageState();
}

class _ShopPageState extends State<ShopPage> {
  final _email = TextEditingController();
  var _cart = 0;
  var _status = '';
  String? _user;
  var _flags = '';

  @override
  void initState() {
    super.initState();
    // Built with FLAGS_USER, the app reads tests/e2e/flags.ts' flags as that user: maestro/flags.yaml waits for it.
    if (_flagsUser.isNotEmpty) unawaited(_readFlags());
  }

  Future<void> _readFlags() async {
    await Shop.loadFlags(_flagsUser);
    await Shop.reportFlags();
    if (mounted) setState(() => _flags = 'Flags read.');
  }

  @override
  void dispose() {
    _email.dispose();
    super.dispose();
  }

  void _addToCart() {
    setState(() => _cart++);
    unawaited(Shop.addToCart());
  }

  void _viewCart() {
    unawaited(Shop.viewCart());
    setState(() => _status = 'Viewing your cart.');
  }

  Future<void> _checkOut() async {
    await Shop.checkOut();
    if (mounted) {
      setState(() => _status = 'The payment failed: it was reported.');
    }
  }

  void _signIn() {
    final email = _email.text.trim();
    if (email.isEmpty) return;
    unawaited(Shop.signIn(email));
    FocusScope.of(context).unfocus();
    setState(() => _user = email);
  }

  void _linkLoyaltyCard(String email) {
    unawaited(Shop.linkLoyaltyCard(email));
    setState(() => _status = 'Loyalty card linked.');
  }

  void _shopForCompany() {
    unawaited(Shop.shopForCompany());
    setState(() => _status = 'Shopping for Oxtrail.');
  }

  Future<void> _signOut() async {
    await Shop.signOut();
    _email.clear();
    if (mounted) {
      setState(() {
        _user = null;
        _status = 'Signed out.';
      });
    }
  }

  @override
  Widget build(BuildContext context) {
    final user = _user;
    return Scaffold(
      appBar: AppBar(title: const Text('Example shop')),
      body: SafeArea(
        child: SingleChildScrollView(
          padding: const EdgeInsets.all(24),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            spacing: 12,
            children: [
              if (_flags.isNotEmpty) Text(_flags),
              const Text('Oxtrail mug, 12 €'),
              // Each id is the button's resource-id on Android, for the Maestro flow.
              _button('add_to_cart', 'Add to cart', _addToCart),
              Text(_cart == 0 ? 'Your cart is empty.' : '$_cart in your cart.'),
              _button('view_cart', 'View cart', _viewCart),
              _button('check_out', 'Check out', _checkOut),
              if (_status.isNotEmpty) Text(_status),
              if (user != null) ...[
                Text('Signed in as $user.'),
                _button(
                  'link_card',
                  'Link loyalty card',
                  () => _linkLoyaltyCard(user),
                ),
                _button(
                  'shop_for_company',
                  'Shop for a company',
                  _shopForCompany,
                ),
                _button('sign_out', 'Sign out', _signOut),
              ] else ...[
                Semantics(
                  identifier: 'email',
                  child: TextField(
                    controller: _email,
                    decoration: const InputDecoration(labelText: 'Email'),
                    keyboardType: TextInputType.emailAddress,
                  ),
                ),
                _button('sign_in', 'Sign in', _signIn),
              ],
            ],
          ),
        ),
      ),
    );
  }

  Widget _button(String id, String label, VoidCallback onPressed) => Semantics(
    identifier: id,
    child: FilledButton(onPressed: onPressed, child: Text(label)),
  );
}
