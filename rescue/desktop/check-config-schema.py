"""Compare generated configuration schema to the exact committed fixture bytes."""

import argparse
import difflib
import hashlib
import json
from pathlib import Path
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--repo', type=Path, required=True)
    parser.add_argument('--generated', type=Path, required=True)
    parser.add_argument('--receipts', type=Path, required=True)
    args = parser.parse_args()
    expected = subprocess.check_output(
        ['git', '-C', str(args.repo), 'show', 'HEAD:codex-rs/core/config.schema.json']
    )
    generated = args.generated.read_bytes()
    # Preserve both inputs and the diff before asserting. Never overwrite source.
    (args.receipts / 'config-schema.committed.json').write_bytes(expected)
    difference = ''.join(difflib.unified_diff(
        expected.decode('utf-8').splitlines(keepends=True),
        generated.decode('utf-8').splitlines(keepends=True),
        fromfile='committed/config.schema.json', tofile='generated/config.schema.json',
    ))
    (args.receipts / 'config-schema.diff').write_text(difference, encoding='utf-8')
    receipt = {'exactBytesMatch': expected == generated,
               'committedSha256': hashlib.sha256(expected).hexdigest(),
               'generatedSha256': hashlib.sha256(generated).hexdigest(),
               'committedBytes': len(expected), 'generatedBytes': len(generated),
               'source': subprocess.check_output(
                   ['git', '-C', str(args.repo), 'rev-parse', 'HEAD'], text=True
               ).strip()}
    try:
        receipt['semanticMatch'] = json.loads(expected) == json.loads(generated)
    except (ValueError, UnicodeDecodeError):
        receipt['semanticMatch'] = False
    (args.receipts / 'config-schema-comparison.json').write_text(
        json.dumps(receipt, indent=2) + '\n', encoding='utf-8'
    )
    print(json.dumps(receipt))
    if expected != generated:
        print(difference)
        raise SystemExit('Generated config schema differs from the committed fixture.')


if __name__ == '__main__':
    main()
