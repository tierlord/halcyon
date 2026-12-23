# Roadmap

## Muss vor der Veröffentlichung

- [x] **Datenbank verschlüsseln** (SQLCipher über `rusqlite` mit
      `bundled-sqlcipher-vendored-openssl`, `crates/halcyon-core/src/dbkey.rs`).
      Zufälliger Schlüssel pro Datenbankdatei im System-Schlüsselbund;
      bestehende unverschlüsselte Datenbanken werden beim ersten Öffnen mit
      `sqlcipher_export` umgestellt. Offen: optionale Passphrase des Nutzers
      (z. B. für Rechner ohne Schlüsselbund).
- [x] OAuth2 für Gmail und Microsoft (`crates/halcyon-core/src/oauth.rs`):
      Anmeldung im Browser mit Loopback-Redirect und PKCE, Refresh-Token im
      Schlüsselbund, XOAUTH2 für IMAP und SMTP. Offen: eigene
      App-Registrierungen bei Google und Microsoft; ohne Client-ID bietet
      der Kontodialog nur das Passwort an.
- [ ] Flag-Änderungen und Löschungen synchronisieren (CONDSTORE/QRESYNC,
      Fallback: Flag-Scan)
- [ ] Ordnernamen in modifiziertem UTF-7 korrekt dekodieren (RFC 3501 5.1.3)
- [ ] HTML-Mails sicher anzeigen (abgeschottetes iframe, externe Inhalte
      standardmäßig blockiert)
- [x] Linux-Pakete (.deb und AppImage) über `.github/workflows/release.yml`
      bei jedem `v*`-Tag als Release-Entwurf. Offen: Flatpak, Signatur.
- [ ] Namensprüfung „Halcyon" (GitHub, crates.io, Paketquellen, Domain)
- [ ] Lizenz final festlegen (derzeit GPL-3.0-or-later)

## Kern

- [ ] Mailtexte und Anhänge laden, Volltextsuche über Inhalte
- [x] IDLE für sofortige Zustellung
- [x] SMTP-Versand mit „Senden rückgängig"
- [x] Entwürfe (lokal gesichert, Kopie im Entwürfe-Ordner des Servers)
- [x] Anhänge senden
- [ ] Signaturen, Formatierung

## Einstellungen

- [ ] Richtiges Einstellungsmenü, darin unter anderem:
  - [ ] Absender-Logos abschaltbar (jede Abfrage verrät der Absender-Domain
        die IP-Adresse)
  - [ ] Ordner „Als Posteingang behandeln" (z. B. web.de „Unbekannt")
  - [ ] Dauer für „Senden rückgängig"

## Komfort-Features

- [ ] **Vorgänge** (Plan: [docs/design/vorgaenge.md](docs/design/vorgaenge.md)): zusammengehörige Mails gruppieren (Threads, Kleinanzeigen,
      Bestellung → Versand → Rechnung)
- [ ] Kontenübergreifende Kategorien: automatisch bei Eindeutigkeit, sonst
      Vorschläge mit Drag & Drop
- [ ] Temporäre Kategorien mit Ablaufzeit (Einmalcodes, Versandmails)
- [ ] Rechnungen erkennen und als PDF mit Name und Datum ablegen
- [ ] **Spam-Erkennung**, möglichst sauber und ohne Cloud:
      1. Urteil des Servers übernehmen (Junk-Ordner, Schlagwörter `$Junk` /
         `$NotJunk`, `X-Spam-Flag`/`X-Spam-Status`/`X-Spam-Score`)
      2. Absender-Echtheit aus `Authentication-Results` (SPF, DKIM, DMARC),
         nicht passende Anzeigenamen („PayPal" von fremder Domain),
         gefälschte Links (Linktext ≠ Ziel)
         – Phishing-Prüfung mit Begründung ist umgesetzt (`phishing.rs`,
         Hinweis im Lesebereich, „Heute" hält Verdächtiges zurück); offen:
         Auswertung von SPF/DKIM einzeln, Lernen aus dem Urteil des Nutzers
      3. Lokal lernender Filter (naiver Bayes über Header und Text), trainiert
         durch „Spam"/„Kein Spam" des Nutzers; Korrekturen auch per
         `$Junk`/`$NotJunk` an den Server zurückmelden
      4. Optional Embeddings aus dem KI-Paket als zusätzliches Merkmal
      Voraussetzung: die Spam- und Authentifizierungs-Header beim Sync
      mitladen. Echte Postfächer dienen nur lokal als Testmaterial, nie als
      Fixtures im Repo.
- [ ] Newsletter erkennen und abbestellen (RFC 8058 One-Click)
- [ ] Einmalcodes mit einem Klick kopieren
- [ ] Snooze
- [ ] „Wartet auf Antwort"-Erinnerungen
- [ ] Optionales KI-Paket (in der App nachladbar, App läuft ohne KI):
      Ähnlichkeitssuche, später lokales LLM, Rechner im Heimnetz oder
      Cloud-KI mit eigenem API-Schlüssel (opt-in, pro Konto, maskiert) –
      siehe [docs/design/klassifizierung.md](docs/design/klassifizierung.md)
- [ ] **Relevanz lernen** (Konzept: [docs/design/relevanz.md](docs/design/relevanz.md)):
      Halcyon fragt anfangs mit drei einfachen Antworten, lernt daraus und aus
      deinem Verhalten und handelt selbst, sobald es sicher ist

## Plattformen

- [x] Linux
- [ ] Windows
- [ ] Android (später)
