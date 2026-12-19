use wasm2uplc::module::{census, parse_module};

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| "doom/build/doom_guest.wasm".into());
    let bytes = std::fs::read(&path).unwrap();
    println!("bytes {}", bytes.len());
    match parse_module(&bytes) {
        Ok(m) => {
            println!("types {}", m.types.len());
            let maxp = m.types.iter().map(|t| t.params.len()).max().unwrap_or(0);
            let maxr = m.types.iter().map(|t| t.results.len()).max().unwrap_or(0);
            let multi = m.types.iter().filter(|t| t.results.len() > 1).count();
            println!("max params {maxp} max results {maxr} multi-result types {multi}");
            println!("funcs declared {} imports {}", m.code.len(), m.func_imports);
            println!("globals {}", m.globals.len());
            for g in &m.globals {
                println!("  global {:?} mut={} imported={} init={:?}", g.ty, g.mutable, g.imported, g.init_ops);
            }
            println!("tables {:?}", m.tables);
            println!("memories {:?}", m.memories);
            println!("exports {:?}", m.exports);
            println!("elems {}", m.elems.len());
            for e in &m.elems {
                println!("  elem table={} active={} off={:?} n={} first={:?}", e.table, e.active, e.offset_ops, e.funcs.len(), e.funcs.first());
            }
            println!("datas {}", m.datas.len());
            for d in &m.datas {
                println!("  data mem={} active={} off={:?} len={}", d.mem, d.active, d.offset_ops, d.data.len());
            }
            println!("data_count {:?}", m.data_count);
            let maxlocals = m.code.iter().map(|f| f.locals.len()).max().unwrap_or(0);
            println!("max declared locals {maxlocals}");
            let c = census(&m);
            println!("unique ops {} total {}", c.len(), c.values().sum::<u32>());
            for (k, v) in &c {
                println!("  {k} {v}");
            }
        }
        Err(e) => println!("PARSE ERROR: {e}"),
    }
}
