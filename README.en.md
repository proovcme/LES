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

## Knowledge Forest in source build 971

| Task | Where to go |
| --- | --- |
| Find a file in a local folder | Open **Лес знаний → Папка на диске** and choose a folder. LES stores the catalog and extracted text in local SQLite. Folder search works without Qdrant. |
| Search across indexed documents | Select **Наборы ЛЕС**. Content search uses the existing Qdrant index. Open the source or carry the selected document into chat. |
| Organize duplicates | Choose **Дубликаты** to see identical files or **Скрыть копии** to group them in the results. **Порядок** lets you preview, apply and undo a filing plan. |

In a local file card, **Найти цитату** reads the original again. **В чат ЛЕС** attaches the file to a chat draft. Generating an answer requires an assigned model. [Knowledge Forest guide in Russian](docs/UNIFIED_FOREST.md) · [Build 971 verification in Russian](docs/acceptance/unified-forest-971.md)

## What is blocking the handover

> Is the construction document package ready to hand over to the client on December 4? What is blocking it, who is responsible, and when do they need to close each issue?

The demo folder contains a handover schedule, an issue tracker, and coordination
minutes. LES checks the handover condition against the tracker and lists the two
blocking issues, their owners, and their deadlines.

![Answer from the project folder with two blocking issues, deadlines, and citations](assets/screenshots/project-release-chat.png)

Open the schedule from the answer to verify the handover condition in the source document.

![Word schedule source view opened from the answer, showing the handover condition](assets/screenshots/project-release-source.png)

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
