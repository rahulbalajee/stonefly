import { createContext, type ReactNode, use, useCallback, useEffect, useState } from "react";
import {
  applyPreferences,
  browserStorage,
  loadPreferences,
  type Preferences,
  savePreferences,
} from "./preferences";

const DARK_QUERY = "(prefers-color-scheme: dark)";

interface PreferencesContextValue {
  preferences: Preferences;
  update: (change: Partial<Preferences>) => void;
}

const PreferencesContext = createContext<PreferencesContextValue | null>(null);

export function PreferencesProvider({ children }: { children: ReactNode }) {
  const [preferences, setPreferences] = useState(() => loadPreferences(browserStorage()));

  useEffect(() => {
    const media = window.matchMedia(DARK_QUERY);
    const apply = () => applyPreferences(document.documentElement, preferences, media.matches);
    apply();
    // Follow the operating system while the theme is "system".
    media.addEventListener("change", apply);
    return () => media.removeEventListener("change", apply);
  }, [preferences]);

  const update = useCallback((change: Partial<Preferences>) => {
    setPreferences((current) => {
      const next = { ...current, ...change };
      savePreferences(browserStorage(), next);
      return next;
    });
  }, []);

  return <PreferencesContext value={{ preferences, update }}>{children}</PreferencesContext>;
}

export function usePreferences(): PreferencesContextValue {
  const value = use(PreferencesContext);
  if (value === null) {
    throw new Error("usePreferences must be used inside <PreferencesProvider>");
  }
  return value;
}
