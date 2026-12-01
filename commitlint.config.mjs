// Conventional commits. Scopes are the top level folders and Rust crates, plus ci and repo.
export default {
  extends: ['@commitlint/config-conventional'],
  rules: {
    'scope-enum': [
      2,
      'always',
      [
        // Top level folders.
        'archive',
        'c2pa',
        'deploy',
        'docs',
        'ios',
        'location-proof',
        'rules',
        'scripts',
        'web',
        // Rust crates.
        'app-attest',
        'bench',
        'crop-proof',
        'fingerprint',
        'fingerprint-ffi',
        'provenance',
        // Not folders.
        'ci',
        'repo',
        // Older names kept because past commits use them.
        'zklp',
        'hyperveritas',
      ],
    ],
    'header-max-length': [2, 'always', 100],
    'body-max-line-length': [1, 'always', 100],
  },
};
