<p align="center"><img src="assets/les-light.svg" alt="LES RAG" width="100%"></p>

<p align="center"><strong>Your documents. Answers with sources.</strong></p>
<p align="center"><a href="README.md">Русский</a> · <a href="https://github.com/proovcme/LES/releases"><strong>Download for Windows</strong></a> · <a href="USER_GUIDE.md">User guide (Russian)</a></p>

LES RAG is a desktop app for searching and chatting with your documents. Connect a model, choose a folder in File Explorer, and ask a question. From an answer, you can open the source document at the relevant page.

## Install on Windows

1. Download the full Windows x64 installer. [LES-RAG-Setup.exe](https://github.com/proovcme/LES/releases/latest/download/LES-RAG-Setup.exe)
2. Run the installer and open **LES RAG** from the Start menu. The installer sets up LES for your Windows user account.
3. In **Models**, assign an answer model and an embedding model, then add a folder to the knowledge base. [User guide (Russian)](USER_GUIDE.md)

To update, close LES and run the installer for the new build. The application
goes in `%LOCALAPPDATA%\Programs\LES Light`. History, settings, and indexes
are stored in `%LOCALAPPDATA%\LES Light`.

The full installer works offline when WebView2 Evergreen Runtime is already installed.
If needed, the installer downloads that component from Microsoft. The LES
installer is unsigned. [Current release and checksums](https://github.com/proovcme/LES/releases/latest)

Installers are published separately from the source code. [All releases](https://github.com/proovcme/LES/releases) · [Source build number](config/version.json)

## Knowledge Forest

Connect one or more local folders. LES keeps the catalog and extracted text in local SQLite. The search box shows matches from folders and connected datasets. Folder search works without Qdrant. An assigned local model can refine weak matches by meaning.

| Task | How it works |
| --- | --- |
| Find a file or archive member | Search covers names and content, including Office documents, EPUB and FB2 books, presentations, EML messages, and files inside ZIP and other archives. An archive’s file card shows how much was read. |
| Browse the file register | Open the register above the file list. It previews summaries and topics, including those for files with no extracted table rows. |
| Build a consolidated register | After indexing, LES shows extracted rows, source locations, and file summaries. Download the register as CSV. |
| Group documents by topic | LES suggests topics based on content. Add your own topics, browse related documents, and rename a topic across the group. |
| Ask about part of an archive | Select the connected folders in chat. LES includes relevant register rows and excerpts, with links to the originals. Answers require an assigned model. |
| Organize duplicates | Use **Дубликаты** and **Скрыть копии** to find or hide identical copies. **Порядок** lets you preview, apply, and undo a filing plan. |

**Consolidated register and file topics.** Open a source from its register row or browse a group of documents by topic.

![Consolidated register from two folders, file summaries, and an editable topic](assets/screenshots/forest-registry-1001.png)

**Question about a selected folder.** The demonstration finds sheet МК-117 and links to the row in the Excel workbook.

![Answer from one selected folder with a link to a register row](assets/screenshots/forest-chat-1001.png)

[File register](assets/screenshots/forest-files-1001.png) · [Excel row citation](assets/screenshots/forest-citation-1001.png) · [Search inside a ZIP archive](assets/screenshots/forest-archive-1001.png) · [Knowledge Forest guide and format limits in Russian](docs/UNIFIED_FOREST.md)

## Forest through MCP

- `list_forest_folders` lists connected folder IDs. Pass them to `search_workspace` to limit search to those folders.
- `read_forest_registry` lists every file in the selected folders and exports saved register rows with source locations and links. Keep following `next_cursor` until the export is complete.
- `read_forest_file_metadata` returns the saved file summary and both suggested and manually assigned topics.

These Forest tools are read-only and available to the instance administrator. [Tool contract in Russian](docs/modules/native-source-mcp.md#подключённые-папки-фореста) · [Build 1001 verification in Russian](docs/acceptance/forest-mcp-1001.md)

## How indexed dataset search works

```mermaid
flowchart LR
    A["External folders"] --> B["Parsing · OCR · chunks"]
    B --> C["SQLite BM25 + Qdrant"]
    Q["Question and selected dataset"] --> D["Hybrid search · RRF"]
    C --> D
    D --> E["Indexed excerpts and neighboring rows"]
    E --> F["One request to the answer model"]
    F --> G["Answer"]
    E --> H["Excerpts and source locations"]
    H --> I["Open the original on demand"]
```

LES watches external folders and updates its index. For a question about a
dataset, LES retrieves indexed excerpts, adds nearby passages or table rows
when needed, and sends a bounded context to the model. Below the answer, you can
see the excerpts the model received and open source pages, sheets, or rows.

Explicit document reading can open the original. API, CLI, and MCP use shared
retrieval and can return sources without calling the answer model.

[Application architecture](docs/LIGHT_ARCHITECTURE.md) · [Retrieval and RRF](docs/modules/rag-ranking.md) · [Source API and MCP](docs/modules/native-source-mcp.md) · [Release history](docs/RELEASE_LEDGER.md)

## What LES is built with

- **Desktop.** Tauri and WebView2 host the Svelte and TypeScript interface.
- **Application.** The Rust runtime starts the local `les-api` and Qdrant processes. The Axum API serves the interface and handles chat, documents, memory, and MCP.
- **Storage and search.** SQLite stores the catalog, history, memory, and BM25 index. Qdrant searches by embedding. Both stores run on the user's computer.
- **Document parsing.** PDFium reads PDFs, Windows OCR handles scans, and Calamine reads Excel files. In `les-document-parsers`, Docling parses Word structure and Xberg extracts PDF tables.
- **Mail.** The Rust API handles IMAP. `LesLightMailPoller.exe` is a read-only C# collector for classic Outlook.
- **Models.** LES connects to a running Ollama instance or an OpenAI-compatible API.
- **External skills.** LES downloads a separate Python runtime the first time an approved script runs.
- **Installation and updates.** NSIS builds the installer. PowerShell verifies the package and handles updates. `les.cmd` runs LES commands, including the MCP server.

DWG, RVT, and IFC require a separate reader bundle. [Preparing the reader bundle](tools/engineering_reader_assets.py)

The full installer contains `light-package.json`, which lists its files and their SHA-256 hashes. [Package build](tools/build_light_package.py) · [Module index](docs/MODULE_INDEX.md) · [Developer guide](docs/public/developer-guide.md)

[MCP, API, and CLI](docs/public/les-light/README.md#для-интеграций) · [Limitations and backlog](docs/BACKLOG.md) · [License](LICENSE)
