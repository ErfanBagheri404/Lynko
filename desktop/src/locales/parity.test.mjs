import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';

const here = new URL('./', import.meta.url);
const en = JSON.parse(readFileSync(new URL('en.json', here), 'utf8'));
const holes = (v) => (v.match(/\{\w+\}/g) || []).sort();

// Every bundle in desktop/src/locales is a supported language. Adding a JSON
// file without wiring LANGS is caught by the type-check build; this test guards
// completeness, and the phone copies must match the desktop text exactly.
const langs = readdirSync(here)
  .filter((f) => f.endsWith('.json') && f !== 'en.json')
  .map((f) => f.replace(/\.json$/, ''));

test('every locale directory is complete', () => {
  for (const section of Object.keys(en)) {
    for (const key of Object.keys(en[section])) {
      assert.equal(typeof en[section][key], 'string');
    }
  }
  assert.ok(langs.length >= 18, `expected 18+ translations, found ${langs.length}`);
});

for (const lang of langs) {
  test(`${lang} supplies every English locale key used by the desktop`, () => {
    const bundle = JSON.parse(readFileSync(new URL(`${lang}.json`, here), 'utf8'));
    for (const [section, entries] of Object.entries(en)) {
      for (const key of Object.keys(entries)) {
        assert.equal(typeof bundle[section]?.[key], 'string', `Missing ${lang} translation: ${section}.${key}`);
        assert.ok(bundle[section][key].trim(), `Empty ${lang} translation: ${section}.${key}`);
        assert.deepEqual(holes(bundle[section][key]), holes(entries[key]),
          `Placeholder mismatch ${lang}: ${section}.${key}`);
      }
    }
  });
}

// The phone ships its own bundle from android/app/src/main/assets/locales; keep
// it in lockstep with the desktop bundle so the two platforms never diverge.
const phoneHere = new URL('../../../android/app/src/main/assets/locales/', import.meta.url);
test('phone bundles match the desktop bundles word for word', () => {
  for (const lang of ['en', ...langs]) {
    const desktop = JSON.parse(readFileSync(new URL(`${lang}.json`, here), 'utf8'));
    const phone = JSON.parse(readFileSync(new URL(`${lang}.json`, phoneHere), 'utf8'));
    assert.deepEqual(phone, desktop, `phone ${lang}.json differs from desktop ${lang}.json`);
  }
});

// The phone UI reads the JSON bundle for most text, but some strings live in
// Android res (settings labels, privacy policy). Each locale must translate
// every string the default values/ folder declares. Android keeps legacy
// qualifiers for two bundles: zh -> values-b+zh+Hans, id -> values-in.
test('every Android res locale translates all default strings', () => {
  const resDir = new URL('../../../android/app/src/main/res/', import.meta.url);
  const read = (dir) => {
    const strings = new Map();
    for (const file of readdirSync(new URL(dir, resDir))) {
      if (!file.endsWith('.xml')) continue;
      const xml = readFileSync(new URL(`${dir}${file}`, resDir), 'utf8');
      for (const m of xml.matchAll(/<string name="([^"]+)"[^>]*>([\s\S]*?)<\/string>/g)) {
        strings.set(m[1], m[2]);
      }
    }
    return strings;
  };
  const resDirFor = (lang) =>
    lang === 'zh' ? 'values-b+zh+Hans/' : lang === 'id' ? 'values-in/' : `values-${lang}/`;
  const defaults = read('values/');
  for (const lang of langs) {
    const dir = resDirFor(lang);
    const translated = read(dir);
    for (const name of defaults.keys()) {
      assert.ok(translated.has(name), `Missing ${dir} string: ${name}`);
      assert.ok(translated.get(name).trim(), `Empty ${dir} string: ${name}`);
    }
  }
});

// The desktop panel copy (enhancements/copy) ships one bundle per language.
// Extra keys silently win over a fallback, missing ones leak English, so the
// key set and every {placeholder} must match the English source.
test('enhancement copy bundles match the English keys and placeholders', () => {
  const dir = new URL('../enhancements/copy/', import.meta.url);
  const en = JSON.parse(readFileSync(new URL('en.json', dir), 'utf8'));
  const enKeys = Object.keys(en).sort();
  for (const file of readdirSync(dir)) {
    if (!file.endsWith('.json') || file === 'en.json') continue;
    const bundle = JSON.parse(readFileSync(new URL(file, dir), 'utf8'));
    assert.deepEqual(Object.keys(bundle).sort(), enKeys, `${file} keys differ from en.json`);
    for (const key of enKeys) {
      assert.ok(bundle[key] && bundle[key].trim(), `${file} has an empty value for ${key}`);
      assert.deepEqual(holes(bundle[key]), holes(en[key]), `${file} placeholders differ for ${key}`);
    }
  }
});

// Code can reference a key that exists in en.json? Trivially yes; the failure
// mode this guards is the reverse: UI code asking for a key nobody added to the
// bundles. Loc.t takes a literal section and key, so walk every call in Kotlin.
test('phone code references only locale keys that exist', () => {
  const dir = new URL('../../../android/app/src/main/java/com/lynko/app/', import.meta.url);
  let calls = 0;
  for (const file of readdirSync(dir)) {
    if (!file.endsWith('.kt')) continue;
    const src = readFileSync(new URL(file, dir), 'utf8');
    let from = 0;
    while (true) {
      const start = src.indexOf('Loc.t(', from);
      if (start === -1) break;
      let i = start + 'Loc.t('.length;
      let depth = 1;
      let inString = false;
      let escape = false;
      for (; i < src.length && depth > 0; i++) {
        const ch = src[i];
        if (inString) {
          if (escape) escape = false;
          else if (ch === '\\') escape = true;
          else if (ch === '"') inString = false;
        } else if (ch === '"') inString = true;
        else if (ch === '(') depth++;
        else if (ch === ')') depth--;
      }
      const inner = src.slice(start + 'Loc.t('.length, i - 1);
      const literals = [...inner.matchAll(/"([^"\\]*(?:\\.[^"\\]*)*)"/g)].map((m) => m[1]);
      assert.ok(literals.length >= 2, `Dynamic Loc.t call in ${file}; use literal keys: ${inner}`);
      const [section, ...keys] = literals;
      for (const key of keys) {
        assert.match(key, /^[a-z0-9_]+$/, `Unexpected non-key literal in Loc.t in ${file}: ${key}`);
        assert.equal(typeof en[section]?.[key], 'string', `Missing locale key ${section}.${key} used in ${file}`);
        calls++;
      }
      from = i;
    }
  }
  assert.ok(calls > 0, 'expected Loc.t calls to audit');
});

// Desktop main bundles: tr(lang, "section", "key") and the per-component
// T = (k) => tr(lang, "section", k) helper (k is typed as string, so tsc does
// not catch a missing key in T("...") calls).
test('desktop code references only locale keys that exist', () => {
  const srcDir = new URL('../', import.meta.url);
  let calls = 0;
  for (const file of ['App.tsx', 'Onboarding.tsx']) {
    const src = readFileSync(new URL(file, srcDir), 'utf8');
    for (const m of src.matchAll(/\btr\(\s*[^,()]+,\s*["']([a-z]+)["']\s*,\s*["']([a-zA-Z0-9_]+)["']/g)) {
      const [, section, key] = m;
      assert.equal(typeof en[section]?.[key], 'string', `Missing locale key ${section}.${key} used in ${file}`);
      calls++;
    }
    const defs = [...src.matchAll(/const\s+T(?:\s*:[^=]+)?\s*=\s*\([^)]*\)\s*=>\s*tr\(\s*[^,()]+,\s*["']([a-z]+)["']\s*,\s*k\s*\)/g)]
      .map((m) => ({ at: m.index, section: m[1] }));
    for (const m of src.matchAll(/(?<![A-Za-z0-9_])T\(\s*["']([a-zA-Z0-9_]+)["']\s*\)/g)) {
      const def = defs.filter((d) => d.at < m.index).at(-1);
      assert.ok(def, `T("${m[1]}") in ${file} has no tr(section, k) definition before it`);
      assert.equal(typeof en[def.section]?.[m[1]], 'string', `Missing locale key ${def.section}.${m[1]} used in ${file}`);
      calls++;
    }
  }
  assert.ok(calls > 0, 'expected desktop locale calls to audit');
});

// Brand names, raw keys and truncated words are the kind of defect tests above
// miss because the key exists. Keep a cheap tripwire on every shipped value.
test('translations never leak raw keys or truncate the Lynko brand', () => {
  const resDir = new URL('../../../android/app/src/main/res/', import.meta.url);
  for (const lang of ['en', ...langs]) {
    const bundle = JSON.parse(readFileSync(new URL(`${lang}.json`, here), 'utf8'));
    for (const [section, entries] of Object.entries(bundle)) {
      for (const [key, value] of Object.entries(entries)) {
        assert.doesNotMatch(value, /\bLyn\b/, `Truncated brand in ${lang} ${section}.${key}`);
        assert.doesNotMatch(value, /^(phone|desktop|settings|toasts|app)\.[a-z0-9_]+$/,
          `Raw locale key leaked as text in ${lang} ${section}.${key}`);
      }
    }
  }
  for (const dir of readdirSync(resDir).filter((d) => d.startsWith('values'))) {
    for (const file of readdirSync(new URL(`${dir}/`, resDir))) {
      if (!file.endsWith('.xml')) continue;
      const xml = readFileSync(new URL(`${dir}/${file}`, resDir), 'utf8');
      for (const m of xml.matchAll(/<string name="([^"]+)"[^>]*>([\s\S]*?)<\/string>/g)) {
        assert.doesNotMatch(m[2], /\bLyn\b/, `Truncated brand in ${dir}/${file}: ${m[1]}`);
      }
    }
  }
});
