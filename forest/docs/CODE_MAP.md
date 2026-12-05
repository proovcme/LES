# Карта кода ЛЕС v2 (`forest/`)

Единый нативный бинарник `les-forest` (Rust) со встроенным веб-интерфейсом (`include_str!`) и двумя лёгкими опциональными локальными воркерами для Apple Silicon (OCR и MLX GPU).

```text
forest/
├── Cargo.toml               # Зависимости Rust (axum, tokio, rusqlite, rayon, calamine, zip, lopdf)
├── README.md                # Обзор, замеры, быстрый старт
├── docs/
│   ├── CODE_MAP.md          # Этот файл — карта модулей
│   └── ARCHITECTURE.md      # Пайплайн, схема БД, формула RRF, HTTP API
├── src/
│   ├── main.rs              # CLI (--root, --port, --db), инициализация состояния, запуск Axum
│   ├── model.rs             # Структуры данных, классификация пород деревьев, типы API
│   ├── db.rs                # SQLite + FTS5 + vec BLOB, гибридный поиск (BM25 + RRF), детали файла
│   ├── indexer.rs           # 4-фазный индексатор: скан, дубли, версии, текст, OCR, нейро-векторы
│   ├── engineering.rs       # Читалка CAD/BIM: DWG (LibreDWG), DXF, IFC (STEP/UTF-16), RVT
│   ├── semantic.rs          # 192-dim fallback-векторы, NeuralIndex (int8), K-Means смысловые поляны
│   ├── neural.rs            # Персистентный IPC-клиент к MLX GPU воркеру (les-embed.py)
│   ├── organizer.rs         # Автосортировка по смыслам: dry-run план, apply (copy/move)
│   ├── journal.rs           # Журнал SQLite, проверка SHA-256 и возобновление отмены
│   └── api.rs               # Маршруты HTTP API, безопасная отдача файлов (verify_inside_root)
├── tools/
│   ├── les-ocr.swift        # Пакетный Apple Vision OCR (VNRecognizeTextRequest, ru-RU + en-US)
│   └── les-embed.py         # MLX GPU эмбеддер (intfloat/multilingual-e5-small, 384-dim int8)
└── web/
    ├── index.html           # Оболочка: шапка, поиск, фильтры, 3 вида, инспектор, модалка уборки
    ├── style.css            # Лесная палитра LES (--forest-floor, --forest-paper, --forest-green)
    ├── app.js               # Состояние UI, опрос статуса, таблица, инспектор, автосортировка
    ├── thicket.js           # 2D-карта «Чаща» (High-DPI Canvas, зум/пан, рощи, тропинка поиска)
    └── forest3d.js          # 3D-лес «От первого лица» (Three.js InstancedMesh, таблички, миникарта)
```

---

## Потоки данных между модулями

```mermaid
flowchart TB
    CLI["src/main.rs<br/>CLI + AppState"] --> IDX["src/indexer.rs<br/>4-фазный конвейер"]
    CLI --> API["src/api.rs<br/>Axum HTTP + статика web/"]

    IDX --> ENG["src/engineering.rs<br/>DWG · DXF · IFC · RVT"]
    IDX --> OCR["tools/les-ocr.swift<br/>Apple Vision OCR"]
    IDX --> NEU["src/neural.rs → tools/les-embed.py<br/>MLX GPU int8 (384-dim)"]
    IDX --> SEM["src/semantic.rs<br/>K-Means поляны + NeuralIndex"]
    IDX --> DB["src/db.rs<br/>SQLite FTS5 + vec BLOB"]

    API --> DB
    API --> SEM
    API --> NEU
    API --> ORG["src/organizer.rs<br/>План уборки + Undo"]

    API --> WEB["web/app.js"]
    WEB --> T2D["web/thicket.js<br/>2D Чаща"]
    WEB --> T3D["web/forest3d.js<br/>3D От первого лица"]
```

---

## Зона ответственности ключевых модулей

| Модуль | Что делает | Где править при доработке |
|---|---|---|
| [model.rs](../src/model.rs) | Определяет породы (`classify_species`), списки текстовых/OCR расширений, контракты JSON | Добавить новое расширение или породу дерева |
| [indexer.rs](../src/indexer.rs) | Обход `WalkDir`, SHA-256 дубли, `normalize_version_stem`, раскладка рощ, запуск парсеров/OCR/MLX | Настроить правила версий, лимиты размера, раскладку рощ |
| [engineering.rs](../src/engineering.rs) | Очистка MTEXT-кодов, `dwgread -O JSON`, парсеры DXF/IFC/RVT | Расширить извлечение таблиц DWG или параметров IFC/RVT |
| [db.rs](../src/db.rs) | Схема SQLite/FTS5, гибридный запрос BM25 + `NeuralIndex` + RRF, загрузка соседей/версий/дублей | Поменять веса BM25, порог косинусного сходства (`0.805`) или SQL-фильтры |
| [semantic.rs](../src/semantic.rs) | `NeuralIndex` (поиск `int8` в RAM), 192-dim fallback, `compute_semantic_layout_dyn` (K-Means + TF-IDF названия полян) | Изменить число кластеров, стоп-слова или алгоритм раскладки полян |
| [organizer.rs](../src/organizer.rs) | Распределение файлов по смысловым папкам и карантину дублей, выбор назначения для копирования и перемещения | Добавить новые правила сортировки (например, архивацию старых версий) |
| [thicket.js](../web/thicket.js) | Отрисовка 2D-карты леса, хит-тест курсора, переключение `folders` / `semantic` | Изменить визуальный стиль рощ, тумана или тропинки |
| [forest3d.js](../web/forest3d.js) | `InstancedMesh` по породам, 3D-таблички (`THREE.Sprite`), миникарта, `WASD`, автотур, `Утро`/`Сумерки` | Добавить новые 3D-модели деревьев, физику коллизий или эффекты |
