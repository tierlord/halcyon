import type { Recipient } from './types'

const ADDRESS = /^[^\s@<>"]+@[^\s@<>"]+\.[^\s@<>"]+$/

/** `Name <a@b>` list as text; names with commas or quotes get quoted. */
export function formatRecipients(list: Recipient[]): string {
  return list
    .map((r) => {
      if (!r.name) return r.address
      const name = /[",;<>@]/.test(r.name) ? `"${r.name.replace(/"/g, '\\"')}"` : r.name
      return `${name} <${r.address}>`
    })
    .join(', ')
}

/** Where the entries start and end: commas inside quotes or angle brackets do not split. */
function entries(input: string): { start: number; end: number }[] {
  const found: { start: number; end: number }[] = []
  let start = 0
  let quoted = false
  let angle = false
  for (let i = 0; i < input.length; i++) {
    const ch = input[i]
    if (ch === '"' && !angle) quoted = !quoted
    else if (ch === '<' && !quoted) angle = true
    else if (ch === '>' && !quoted) angle = false
    if (!quoted && !angle && (ch === ',' || ch === ';' || ch === '\n')) {
      found.push({ start, end: i })
      start = i + 1
    }
  }
  found.push({ start, end: input.length })
  return found
}

/** The entry the caret is in, without the spaces around it. */
export function entryAt(input: string, caret: number): { start: number; end: number; text: string } {
  const { start, end } = entries(input).find((e) => caret <= e.end) ?? { start: 0, end: input.length }
  const raw = input.slice(start, end)
  const text = raw.trim()
  const from = start + (raw.length - raw.trimStart().length)
  return { start: from, end: from + text.length, text }
}

/** Known addresses whose name or address has a word starting with what was typed. */
export function matchRecipients(
  known: Recipient[],
  typed: string,
  taken: Set<string>,
  limit = 6,
): Recipient[] {
  const words = typed.toLowerCase().split(/\s+/).filter(Boolean)
  if (!words.length) return []
  const found: Recipient[] = []
  for (const r of known) {
    if (taken.has(r.address)) continue
    const text = `${r.name ?? ''} ${r.address}`.toLowerCase()
    const starts = [r.address, ...text.split(/[\s@._+,"()-]+/)]
    // "example.org" as a whole, not only its parts.
    starts.push(r.address.slice(r.address.indexOf('@') + 1))
    if (words.every((w) => starts.some((s) => s.startsWith(w)))) found.push(r)
    if (found.length === limit) break
  }
  return found
}

/**
 * Parses what the user typed: addresses separated by comma, semicolon or
 * line break, each either `a@b`, `<a@b>` or `Name <a@b>`. Commas inside
 * quotes or angle brackets do not split ("Muster, Max" <m@x>).
 */
export function parseRecipients(input: string): {
  recipients: Recipient[]
  invalid: string[]
} {
  const parts = entries(input).map((e) => input.slice(e.start, e.end))

  const recipients: Recipient[] = []
  const invalid: string[] = []
  const seen = new Set<string>()
  for (const raw of parts.map((p) => p.trim()).filter(Boolean)) {
    const m = raw.match(/^(.*?)\s*<([^<>]+)>$/)
    let name: string | null = null
    let address = raw
    if (m) {
      name =
        m[1]
          .trim()
          .replace(/^"(.*)"$/, '$1')
          .replace(/\\"/g, '"')
          .trim() || null
      address = m[2].trim()
    }
    address = address.toLowerCase()
    if (!ADDRESS.test(address)) {
      invalid.push(raw)
      continue
    }
    if (seen.has(address)) continue
    seen.add(address)
    recipients.push({ name, address })
  }
  return { recipients, invalid }
}
