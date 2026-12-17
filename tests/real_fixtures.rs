//! Checks against real DTEK responses saved to disk (skipped unless the env vars are set):
//! - `DTEK_PAGE_FIXTURE`: saved https://www.dtek-dnem.com.ua/ua/shutdowns HTML
//! - `DTEK_AJAX_FIXTURE`: saved `getHomeNum` JSON answer

use dtek_parse::address::{StreetCatalog, StreetHouses};
use dtek_parse::groups;
use dtek_parse::render::{self, Plain};
use dtek_parse::site::{content_hash, parse_page};

#[test]
fn real_page() {
    let Ok(path) = std::env::var("DTEK_PAGE_FIXTURE") else {
        eprintln!("DTEK_PAGE_FIXTURE not set, skipping");
        return;
    };
    let html = std::fs::read_to_string(path).unwrap();
    let page = parse_page(&html).unwrap();
    let mut ids: Vec<String> = page.snapshot.schedules.keys().cloned().collect();
    groups::sort_groups(&mut ids);
    println!("groups: {:?}", ids);
    println!("fact update: {}", page.snapshot.fact_update);
    println!("names: {}", page.snapshot.group_names.len());
    assert!(!ids.is_empty());
    assert!(page.csrf_token.is_some());
    assert!(page.streets.len() > 100);

    let first = &page.snapshot.schedules[&ids[0]];
    println!(
        "{}",
        render::render_group_schedule(
            &Plain,
            first,
            &first.group_name,
            &page.snapshot.fact_update,
            "0000"
        )
    );

    let cat = StreetCatalog::new(&page.streets, content_hash(&page.streets_json));
    let ci = cat.search_cities("Дніпро", 3);
    println!(
        "cities for 'Дніпро': {:?}",
        ci.iter().map(|&i| &cat.cities[i]).collect::<Vec<_>>()
    );
    assert_eq!(cat.cities[ci[0]], "м. Дніпро");
    let si = cat.search_streets(ci[0], "конотопська", 3);
    println!(
        "streets: {:?}",
        si.iter()
            .map(|&i| &cat.streets[ci[0]][i])
            .collect::<Vec<_>>()
    );
    assert_eq!(cat.streets[ci[0]][si[0]], "вул. Конотопська");
    let dnipro = ci[0];
    for q in [
        "Сонячна Набережна",
        "Сонячна",
        "Набережна Перемоги",
        "Січеславська набережна",
        "Конотопська",
        "просп Яворницького",
        "Яворницького",
    ] {
        let confident = cat
            .confident_street(dnipro, q)
            .map(|i| cat.streets[dnipro][i].as_str());
        let top: Vec<&str> = cat
            .search_streets(dnipro, q, 3)
            .iter()
            .map(|&i| cat.streets[dnipro][i].as_str())
            .collect();
        println!("{q:>24} -> confident {:?}, top {:?}", confident, top);
    }
    assert_eq!(
        cat.confident_street(dnipro, "Сонячна Набережна")
            .map(|i| cat.streets[dnipro][i].as_str()),
        Some("вул. Сонячна набережна")
    );
    assert_eq!(
        cat.confident_street(dnipro, "Сонячна")
            .map(|i| cat.streets[dnipro][i].as_str()),
        Some("вул. Сонячна")
    );
    for q in [
        "Дніпро",
        "Кам'янське",
        "Павлоград",
        "Новомосковськ",
        "Іванівка",
    ] {
        println!(
            "{q:>24} -> confident {:?}, top {:?}",
            cat.confident_city(q).map(|i| &cat.cities[i]),
            cat.search_cities(q, 3)
                .iter()
                .map(|&i| &cat.cities[i])
                .collect::<Vec<_>>()
        );
    }
    assert_eq!(
        cat.confident_city("Дніпро").map(|i| cat.cities[i].as_str()),
        Some("м. Дніпро")
    );
    let si = cat.search_streets(ci[0], "Яворницького", 5);
    println!(
        "streets: {:?}",
        si.iter()
            .map(|&i| &cat.streets[ci[0]][i])
            .collect::<Vec<_>>()
    );
}

#[test]
fn real_ajax() {
    let Ok(path) = std::env::var("DTEK_AJAX_FIXTURE") else {
        eprintln!("DTEK_AJAX_FIXTURE not set, skipping");
        return;
    };
    let answer: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let sh = StreetHouses::from_answer("м. Дніпро", "вул. Конотопська", &answer, 0);
    println!(
        "houses: {} update: {}",
        sh.houses.len(),
        sh.update_timestamp
    );
    assert!(!sh.houses.is_empty());
    let house = sh.find_house("27").unwrap();
    let key = dtek_parse::address::AddressKey::new("м. Дніпро", "вул. Конотопська", house);
    println!(
        "{}",
        render::render_house(&Plain, &key, &sh.houses[house], &sh.update_timestamp, None)
    );
    let quiet = sh.houses.values().find(|h| !h.has_outage()).unwrap();
    println!(
        "{}",
        render::render_house(&Plain, &key, quiet, &sh.update_timestamp, None)
    );
}
