import type { Lang } from '../locales';
import en from './copy/en.json';
import fa from './copy/fa.json';
import zh from './copy/zh.json';
import fr from './copy/fr.json';
import de from './copy/de.json';
import es from './copy/es.json';
import it from './copy/it.json';
import pt from './copy/pt.json';
import ru from './copy/ru.json';
import ar from './copy/ar.json';
import hi from './copy/hi.json';
import ja from './copy/ja.json';
import ko from './copy/ko.json';
import tr from './copy/tr.json';
import nl from './copy/nl.json';
import pl from './copy/pl.json';
import id from './copy/id.json';
import vi from './copy/vi.json';
import uk from './copy/uk.json';

const tables: Record<Lang, Record<string, string>> = {
  en, fa, zh, fr, de, es, it, pt, ru, ar, hi, ja, ko, tr, nl, pl, id, vi, uk,
};

export type EnhancementKey = keyof typeof en;

export const text = (lang: Lang, key: EnhancementKey) => tables[lang]?.[key] || en[key];
