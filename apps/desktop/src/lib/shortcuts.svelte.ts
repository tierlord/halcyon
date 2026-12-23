// Keyboard shortcuts: one switch for the single-key shortcuts (j, k, r, / …)
// and the list shown in the overview dialog. Single keys can fire by accident,
// for example with speech input or a slipped finger; WCAG 2.1.4 asks for a way
// to turn them off. Arrow keys, Esc, Entf and Strg combinations stay on: they
// are ordinary keyboard operation, not shortcuts.

const STORAGE_KEY = 'halcyon.shortcuts'

function readStored(): boolean {
  try {
    return localStorage.getItem(STORAGE_KEY) !== 'off'
  } catch {
    return true
  }
}

let enabled = $state(readStored())

export function shortcutsEnabled(): boolean {
  return enabled
}

export function setShortcutsEnabled(next: boolean) {
  enabled = next
  try {
    if (next) localStorage.removeItem(STORAGE_KEY)
    else localStorage.setItem(STORAGE_KEY, 'off')
  } catch {
    // Ignore storage errors.
  }
}

export interface Shortcut {
  /** Alternative keys, each a list of keys pressed together. */
  keys: string[][]
  label: string
}

export interface ShortcutGroup {
  title: string
  items: Shortcut[]
}

export const SHORTCUT_GROUPS: ShortcutGroup[] = [
  {
    title: 'Bewegen',
    items: [
      { keys: [['↓'], ['j']], label: 'Nächste Nachricht' },
      { keys: [['↑'], ['k']], label: 'Vorige Nachricht' },
      { keys: [['/'], ['Strg', 'K']], label: 'Suchen' },
      { keys: [['Esc']], label: 'Suche leeren, Fenster schließen' },
      { keys: [['?']], label: 'Diese Übersicht' },
    ],
  },
  {
    title: 'Schreiben',
    items: [
      { keys: [['c']], label: 'Neue Nachricht' },
      { keys: [['r']], label: 'Antworten' },
      { keys: [['a']], label: 'Allen antworten' },
      { keys: [['f']], label: 'Weiterleiten' },
      { keys: [['Strg', 'Enter']], label: 'Senden' },
    ],
  },
  {
    title: 'Mehrere auswählen',
    items: [
      { keys: [['Strg', 'Klick'], ['x']], label: 'Mail dazunehmen oder weglassen' },
      { keys: [['Umschalt', 'Klick']], label: 'Alles bis hierher auswählen' },
      { keys: [['Umschalt', '↓'], ['Umschalt', '↑']], label: 'Auswahl erweitern' },
      { keys: [['Strg', 'A']], label: 'Alle in der Liste auswählen' },
      { keys: [['Esc']], label: 'Auswahl aufheben' },
    ],
  },
  {
    title: 'Ordnen',
    items: [
      { keys: [['u']], label: 'Gelesen / ungelesen' },
      { keys: [['s']], label: 'Markieren' },
      { keys: [['Entf'], ['#']], label: 'Löschen' },
    ],
  },
]

/** Single character keys (letters, / # ?) are the ones the switch turns off. */
export function isCharacterKey(key: string): boolean {
  return /^[a-z/#?]$/i.test(key)
}

/** " (R)" for a tooltip; empty while the single-key shortcuts are off. */
export function keyHint(key: string): string {
  return enabled ? ` (${key})` : ''
}

/** Whether a combination still works with the switch off. */
export function staysOn(combo: string[]): boolean {
  return combo.length > 1 || !isCharacterKey(combo[0])
}
