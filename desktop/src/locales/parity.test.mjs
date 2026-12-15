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
