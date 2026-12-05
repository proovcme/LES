fn labels(rows: &[Value]) -> BTreeSet<&str> {
    rows.iter().map(|p| p["payload"]["file_name"].as_str().unwrap()).collect()
}

fn lexical_hits(database: &std::path::Path, q: &str) -> Vec<Value> {
    let tokens = lexical::query(q).unwrap();
    let terms: Vec<_> = tokens["documents"][0]["terms"].as_object().unwrap().keys().collect();
    bm25::execute(&json!({"action":"search","database":database,"revision":"1",
        "terms":terms,"limit":128,"dataset_ids":["demo"]})).unwrap()["hits"].as_array().unwrap().clone()
}

fn main() {
    let db = std::env::current_dir().unwrap().join("test.sqlite");
    let handle = bm25::execute(&json!({"action":"begin","database":db})).unwrap()["handle"].clone();
    let mut records = Vec::new();
    let mut postings = Vec::new();
    let mut insert = |file: String, text: String| {
        let id = records.len();
        let words = lexical::current(&[text.clone()]).unwrap();
        let payload = json!({"file_name":file,"dataset_id":"demo","node_role":"evidence","text":text,"chunk_ord":id});
        postings.push(json!({"id":id.to_string(),"terms":words["documents"][0]["terms"],"payload":payload}));
        records.push(json!({"id":id,"payload":payload}));
    };
    for i in 0..80 {
        insert("A.txt".into(), format!("Вентиляция. Вентиляция. Позиция {i}."));
    }
    for i in 1..=5 {
        insert(format!("B{i}.txt"), format!("Проектная вентиляция здания. Расчёт приведён в приложении {i}."));
    }
    insert("C.txt".into(), "IP-видеокамера".into());
    insert("D.txt".into(), "Насос ПВ-1".into());
    insert("E.txt".into(), "Шкаф АБ-17".into());
    bm25::execute(&json!({"action":"put","handle":handle,"points":postings})).unwrap();
    bm25::execute(&json!({"action":"commit","handle":handle,"expected_count":postings.len(),"revision":"1"})).unwrap();
    let lexical: Vec<_> = lexical_hits(&db,"вентиляция").iter().map(|hit| {
        let id: usize = hit[0].as_str().unwrap().parse().unwrap();
        let mut row = records[id].clone();
        row["score"] = hit[1].clone();
        row
    }).collect();
    // Controlled dense ranking isolates the behavior of fusion and admission.
    let dense = lexical.iter().enumerate().map(|(i,row)| {
        let mut point = row.clone();
        point["score"] = json!(0.9 - i as f64 / 500.);
        point
    }).collect();
    let ranked = retrieval_fusion::retrieve(&[dense,lexical.clone()],64,10.,"rrf",false).unwrap();
    let units = reading_units(&ranked);
    println!("BM25: {} hits / {} files; RRF: {} hits / {} files; chat: {:?}; first search page: {:?}",
             lexical.len(),labels(&lexical).len(),ranked.len(),labels(&ranked).len(),
             labels(&units[..10]),labels(&units[..12]));
    for query in ["IP-видеокамера","видеокамера","ПВ-1","ПВ 1","АБ-17","АБ–17"] {
        let hits = lexical_hits(&db,query);
        if query == "ПВ 1" {
            let first: usize = hits[0][0].as_str().unwrap().parse().unwrap();
            assert_eq!(records[first]["payload"]["file_name"], "D.txt");
        }
        let items: Vec<_> = hits.iter().map(|h| {
            let id: usize = h[0].as_str().unwrap().parse().unwrap();
            records[id].clone()
        }).collect();
        println!("BM25 {query:?}: {:?}",labels(&items));
    }

    let pdf: Vec<_> = (0..4).map(|i| {
        let mut p = json!({"id":i,"payload":{"file_name":"A.pdf","dataset_id":"demo","source_sha256":"v",
            "page":1,"parent_id":"p","chunk_ord":i,"text":format!("Факт {i}")}});
        if i==0 {
            p["payload"]["pdf_page_view_schema"] = json!("les.pdf-page-view.v1");
            p["payload"]["pdf_page_view"] = json!("Факт 0; Факт 1; Факт 2; Факт 3");
        }
        p
    }).collect();
    let units = reading_units(&pdf);
    let read = indexed_neighbors(units.clone(),&json!({"sections":[{"points":pdf}]}));
    println!("PDF {} -> {} -> {:?}",pdf.len(),units.len(),
             read.iter().map(|p| &p["payload"]["text"]).collect::<Vec<_>>());

    let chunks: Vec<_> = (0..10).map(|i| json!({"id":i,"payload":{
        "file_name":format!("{i}.txt"),"text":"a".repeat(1150),"chunk_ord":1}})).collect();
    let neighbors: Vec<_> = (0..6).map(|i| json!({"id":i+10,"payload":{
        "file_name":format!("{i}.txt"),"text":"b".repeat(1150),"chunk_ord":2}})).collect();
    let expanded = indexed_neighbors(chunks.clone(),&json!({"sections":[{"points":neighbors}]}));
    for (name,rows) in [("ranked",chunks),("expanded",expanded)] {
        let ids: Vec<_> = prefix(&rows,10000,None).iter().map(|p| p["id"].as_u64().unwrap()).collect();
        println!("packet {name}: {ids:?}");
    }

    for q in ["Где длина кабеля?", "Что в «Ведомость кабелей.xlsx»?", "Покажи длину из XLSX", "Что в Кабели.xlsx?"] {
        let names = books::names(q);
        let mut ranked = json!({"result":{"passages":[{"source":{"doc_name":"Ведомость кабелей.xlsx"}},
            {"source":{"doc_name":"Кабели.xlsx"}},{"source":{"doc_name":"Проект.pdf"}}]}});
        books::remove_unrequested_books(&mut ranked,&names);
        let kept: Vec<_> = ranked["result"]["passages"].as_array().unwrap().iter().map(|p| &p["source"]["doc_name"]).collect();
        println!("workbooks {q:?} / {names:?} -> {kept:?}");
    }
}
