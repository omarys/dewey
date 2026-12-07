# Dewey

Dewey is a keyboard-driven TUI library manager and orchestration brain for comic, manga, manhwa, and light-novel collections, managing metadata, reading progress, and external companion tools.

## Language

### Core Entities

**Library**:
The designated local root directory containing Series folders, scanned by Dewey to discover content and synchronize state.
_Avoid_: Collection, workspace, book directory

**Series**:
A cohesive comic, manga, manhwa, or light-novel work consisting of an ordered sequence of Chapters, cover art, and metadata. Identity is the title *and* the Media Kind: a comic and a light novel of the same name are two Series, because they are read differently and downloaded differently.
_Avoid_: Title, book, comic, folder

**Media Kind**:
What a Series essentially is — `Comic` (manga, manhwa, comicbook) or `Prose` (light novel). Derived from the Category's first path segment: `Light Novel` is Prose, everything else (including an unshelved Series) is Comic. It is the only part of a Category that participates in Series identity.
_Avoid_: Format, type, genre

**Chapter**:
A single numbered installment within a Series, identified by a fractional chapter number, which can be backed by a local Archive, a local text file, or a pending remote download.
_Avoid_: Issue, episode, installment, file

**Archive**:
The physical local container file (`.cbz`, `.zip`, `.cbr`, `.pdf`, `.epub`) holding compressed page images for a downloaded Chapter.
_Avoid_: Zip, comic file, payload, bundle

**Text Chapter**:
A Chapter backed by a plain-text file (`.txt`, `.md`) rather than an Archive, recognised only when its filename carries a chapter number. It has no page count and is read outside Dewey — markdown in a markdown viewer (Leaf, then Glow), anything else in the editor. A Series whose chapters are text is a light novel.
_Avoid_: Novel file, ebook, document

**Progress**:
The persisted reading state for a Chapter, strictly bounded to `[0, page_count]`, with an explicit completion status and timestamp.
_Avoid_: Bookmark, global page offset, read state

**Reading Mode**:
The directional presentation format for a Series or Chapter, specifically `webtoon` (continuous vertical strip) or `manga`/`comic` (paged view).
_Avoid_: Layout mode, view style, format

### Architecture & System

**Companion Tool**:
A standalone child-process utility spawned and orchestrated by Dewey, specifically Continuum (GTK4 reader) or Labrador (chapter scraper).
_Avoid_: Plugin, internal module, extension

**Storage Profile**:
An operational I/O configuration (`Fast` vs `Usb`) that tunes SQLite memory-mapping, scanner thread pool concurrency, and reader archive pre-buffering to the storage medium.
_Avoid_: Theme, performance tier, hardware mode

### Import & Classification

**Category**:
A Series' primary type, stored as free text and doubling as the directory-name fragment when a Series is downloaded, where `Manga`, `Manhwa` and `Comicbook` are the values the importer produces.
_Avoid_: Genre, tag, label, collection

**Type Tag**:
One of Komikku's category assignments `Manga`, `Manhwa`, `Comics`; the only kind of tag that sets a Series' Category and leaves the Series visible.
_Avoid_: Main category, primary genre

**Rating Bucket**:
Any other Komikku category — `H`, `Best`, `Good`, `Okay`, `Unrated`, `Partial` — recorded as metadata because it grades a Series rather than describing its type.
_Avoid_: Rating, score, tier, status

**Hidden Series**:
A Series excluded from the default TUI list; a Series with no Type Tag is imported hidden so untriaged entries stay out of the way.
_Avoid_: Archived, deleted, filtered out

**Komikku Backup**:
A gzipped Protocol Buffers snapshot (`.tachibk`) exported by Komikku/Tachiyomi, imported with `--import-komikku`.
_Avoid_: Export file, dump, archive

**LNReader Backup**:
A `.zip` archive exported by LNReader (`Version.json`, `Category.json`, `Plugins.json`, `NovelAndChapters/*.json`), imported with `--import-lnreader` with every entry tagged as `Light Novel` (`MediaKind::Prose`).
_Avoid_: Novel dump, zip backup
