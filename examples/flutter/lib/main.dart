import 'dart:async';

import 'package:material_ui/material_ui.dart';
import 'package:posthog_flutter/posthog_flutter.dart';

import 'shop.dart';

// `flutter run --dart-define=OXTRAIL_HOST=… --dart-define=OXTRAIL_TOKEN=phc_…` points the app at your server.
const _host = String.fromEnvironment(
  'OXTRAIL_HOST',
  defaultValue: 'http://localhost:8000',
);
const _token = String.fromEnvironment('OXTRAIL_TOKEN');

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  await Shop.start(host: _host, token: _token, replay: true);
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
  String? _user;

  @override
  void dispose() {
    _email.dispose();
    super.dispose();
  }

  void _addToCart() {
    setState(() => _cart++);
    unawaited(Shop.addToCart());
  }

  void _signIn() {
    final email = _email.text.trim();
    if (email.isEmpty) return;
    unawaited(Shop.signIn(email));
    setState(() => _user = email);
  }

  @override
  Widget build(BuildContext context) {
    final user = _user;
    return Scaffold(
      appBar: AppBar(title: const Text('Example shop')),
      body: SafeArea(
        child: Padding(
          padding: const EdgeInsets.all(24),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            spacing: 12,
            children: [
              const Text('Oxtrail mug, 12 €'),
              FilledButton(
                onPressed: _addToCart,
                child: const Text('Add to cart'),
              ),
              Text(_cart == 0 ? 'Your cart is empty.' : '$_cart in your cart.'),
              if (user != null)
                Text('Signed in as $user.')
              else ...[
                // The id is the field's resource-id on Android, for the Maestro flow.
                Semantics(
                  identifier: 'email',
                  child: TextField(
                    controller: _email,
                    decoration: const InputDecoration(labelText: 'Email'),
                    keyboardType: TextInputType.emailAddress,
                  ),
                ),
                FilledButton(onPressed: _signIn, child: const Text('Sign in')),
              ],
            ],
          ),
        ),
      ),
    );
  }
}
