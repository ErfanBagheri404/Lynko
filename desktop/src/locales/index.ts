import en from "./en.json";
import fa from "./fa.json";
import zh from "./zh.json";
import fr from "./fr.json";
import de from "./de.json";
import es from "./es.json";
import it from "./it.json";
import pt from "./pt.json";
import ru from "./ru.json";
import ar from "./ar.json";
import hi from "./hi.json";
import ja from "./ja.json";
import ko from "./ko.json";
import tr from "./tr.json";
import nl from "./nl.json";
import pl from "./pl.json";
import id from "./id.json";
import vi from "./vi.json";
import uk from "./uk.json";

export type Lang =
  | "en" | "fa" | "zh" | "fr" | "de" | "es" | "it" | "pt" | "ru" | "ar"
  | "hi" | "ja" | "ko" | "tr" | "nl" | "pl" | "id" | "vi" | "uk";

const bundles: Record<Lang, typeof en> = {
  en, fa, zh, fr, de, es, it, pt, ru, ar, hi, ja, ko, tr, nl, pl, id, vi, uk,
};

/**
 * Dot-path lookup, e.g. t("nav_devices").
 * Falls back to English, then the key itself — missing keys never crash.
 */
export function t(lang: Lang, section: "desktop" | "settings" | "toasts" | "phone", key: string): string {
  const b = bundles[lang]?.[section] as Record<string, string> | undefined;
  const v = b?.[key];
  if (typeof v === "string" && v.length > 0) return v;
  const enV = (en[section] as Record<string, string>)[key];
  return typeof enV === "string" ? enV : key;
}

export const LANGS: { id: Lang; label: string; autonym: string }[] = [
  { id: "en", label: "English", autonym: "English" },
  { id: "fa", label: "Persian", autonym: "فارسی" },
  { id: "zh", label: "Chinese", autonym: "简体中文" },
  { id: "ar", label: "Arabic", autonym: "العربية" },
  { id: "de", label: "German", autonym: "Deutsch" },
  { id: "es", label: "Spanish", autonym: "Español" },
  { id: "fr", label: "French", autonym: "Français" },
  { id: "hi", label: "Hindi", autonym: "हिन्दी" },
  { id: "id", label: "Indonesian", autonym: "Bahasa Indonesia" },
  { id: "it", label: "Italian", autonym: "Italiano" },
  { id: "ja", label: "Japanese", autonym: "日本語" },
  { id: "ko", label: "Korean", autonym: "한국어" },
  { id: "nl", label: "Dutch", autonym: "Nederlands" },
  { id: "pl", label: "Polish", autonym: "Polski" },
  { id: "pt", label: "Portuguese", autonym: "Português" },
  { id: "ru", label: "Russian", autonym: "Русский" },
  { id: "tr", label: "Turkish", autonym: "Türkçe" },
  { id: "uk", label: "Ukrainian", autonym: "Українська" },
  { id: "vi", label: "Vietnamese", autonym: "Tiếng Việt" },
];

const RTL = new Set<Lang>(["fa", "ar"]);

export const isRTL = (lang: Lang) => RTL.has(lang);
