import 'package:flutter_test/flutter_test.dart';
// The facade alone: an app catches what the SDK throws without depending on
// the platform interface.
import 'package:warren_sdk/warren_sdk.dart';

void main() {
  test('a refused /v3 signed document can be caught through the facade', () {
    Object caught(WarrenError error) {
      try {
        throw error;
      } on WarrenDocumentWithdrawnError catch (e) {
        return e;
      } on WarrenDocumentRefusedError catch (e) {
        return e;
      }
    }

    expect(
      caught(const WarrenDocumentWithdrawnError(message: 'withdrawn')),
      isA<WarrenDiscoveryError>()
          .having((e) => e.code, 'code', 'discovery/document-withdrawn'),
    );
    expect(
      caught(const WarrenDocumentRefusedError(message: 'refused')),
      isA<WarrenDiscoveryError>()
          .having((e) => e.code, 'code', 'discovery/document-refused'),
    );
  });
}
