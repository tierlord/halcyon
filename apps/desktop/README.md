# Halcyon Desktop

Tauri 2 + Svelte 5 + TypeScript.

```bash
pnpm install
pnpm tauri dev    # App mit echtem Kern und deinen Konten
pnpm dev          # Nur die Oberfläche im Browser, mit Testdaten
```

Im Browser (ohne Tauri) liefert `src/lib/api.ts` Testdaten aus
`src/lib/mock.ts`. So lässt sich die Oberfläche ohne Konten entwickeln.
Ein Build über `pnpm tauri build` enthält diese Testdaten nicht
(siehe `vite.config.ts`); mit `VITE_HALCYON_MOCK=1` bleiben sie für eine
Vorführversion drin.
