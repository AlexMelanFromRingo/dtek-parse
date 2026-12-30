//! DTEK Parser CLI
//!
//! Command-line interface for the DTEK power outage schedule parser.

use anyhow::{Result, anyhow};
use clap::{Parser, Subcommand};
use dtek_parse::address::{AddressKey, StreetCatalog};
use dtek_parse::render::{self, Plain};
use dtek_parse::{DTEKParser, DtekSession, groups};

#[derive(Parser)]
#[command(name = "dtek-cli")]
#[command(about = "DTEK power outage schedule parser", long_about = None)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// List all available outage groups
    ListGroups,

    /// Get schedule for a specific group
    Group {
        /// Group name (e.g., GPV14.1 or 14.1)
        group: String,

        /// Show only outages (merged ranges)
        #[arg(short, long)]
        outages_only: bool,
    },

    /// Address lookup: group of the house + emergency outage info (fuzzy names allowed)
    Address {
        /// City (e.g., "Дніпро")
        city: String,

        /// Street (e.g., "Конотопська"); use "" for settlements without streets
        street: String,

        /// House number (e.g., "27"); omit to list houses
        house: Option<String>,
    },

    /// Get schedules for ALL groups at once
    AllGroups,

    /// List available cities
    ListCities {
        /// Filter cities by name
        #[arg(short, long)]
        filter: Option<String>,
    },

    /// List streets in a city
    ListStreets {
        /// City name (fuzzy)
        city: String,

        /// Filter streets by name
        #[arg(short, long)]
        filter: Option<String>,
    },

    /// Test bypass methods (diagnostics)
    TestBypass,
}

fn test_bypass_methods() -> Result<()> {
    println!("Діагностика доступу до сайту ДТЕК\n");
    let curl = dtek_parse::site::detect_curl();
    println!(
        "Клієнт: {}{}",
        curl.description,
        if curl.impersonate {
            ""
        } else {
            " ⚠️ звичайний curl зараз блокується сайтом; встановіть curl-impersonate або вкажіть DTEK_CURL"
        }
    );
    #[cfg(feature = "browser")]
    println!("headless_chrome fallback: увімкнено");
    #[cfg(not(feature = "browser"))]
    println!("headless_chrome fallback: вимкнено (cargo build --features browser)");

    let routes = dtek_parse::site::Route::from_env();
    println!(
        "Маршрути (DTEK_PROXY): {}",
        routes
            .iter()
            .map(|r| r.display())
            .collect::<Vec<_>>()
            .join(" → ")
    );
    for route in routes {
        println!("\nПробне завантаження сторінки ({})…", route.display());
        let mut session = DtekSession::with_routes(vec![route]);
        match session.load_page() {
            Ok(page) => println!(
                "✅ OK: {} черг, {} населених пунктів, CSRF: {}",
                page.snapshot.schedules.len(),
                page.streets.len(),
                if page.csrf_token.is_some() {
                    "є"
                } else {
                    "немає"
                }
            ),
            Err(e) => println!("❌ {}", e),
        }
    }
    Ok(())
}

fn resolve_city(cat: &StreetCatalog, query: &str) -> Result<usize> {
    cat.city_index(query)
        .or_else(|| cat.best_city(query))
        .ok_or_else(|| anyhow!("Населений пункт '{}' не знайдено", query))
}

fn main() -> Result<()> {
    dtek_parse::init_logging("warn");
    let cli = Cli::parse();
    let mut parser = DTEKParser::new()?;

    match cli.command {
        Commands::ListGroups => {
            let groups = parser.list_groups()?;
            println!("Доступні черги ({}):", groups.len());
            for group in groups {
                println!("  • {} ({})", group, groups::short_label(&group));
            }
        }

        Commands::Group {
            group,
            outages_only,
        } => {
            let id = groups::normalize_group_input(&group).unwrap_or(group);
            let data = parser.get_group_schedule(&id)?;
            if outages_only {
                for date in data.get_sorted_dates() {
                    if let Some(text) = data.schedules[date].format_outages_only() {
                        println!("{}", text);
                    }
                }
            } else {
                println!(
                    "{}",
                    render::render_group_schedule(
                        &Plain,
                        &data,
                        &data.group_name,
                        &data.update_time,
                        "0000-00-00"
                    )
                );
            }
        }

        Commands::Address {
            city,
            street,
            house,
        } => {
            let streets_map: std::collections::BTreeMap<String, Vec<String>> = parser
                .list_cities()?
                .into_iter()
                .map(|c| {
                    let s = parser.list_streets(&c).unwrap_or_default();
                    (c, s)
                })
                .collect();
            let cat = StreetCatalog::new(&streets_map, String::new());
            let ci = resolve_city(&cat, &city)?;
            let street_name = if cat.city_without_streets(ci) || street.is_empty() {
                String::new()
            } else {
                let si = cat
                    .street_index(ci, &street)
                    .or_else(|| cat.best_street(ci, &street))
                    .ok_or_else(|| {
                        anyhow!("Вулицю '{}' не знайдено в {}", street, cat.cities[ci])
                    })?;
                cat.streets[ci][si].clone()
            };
            let city_name = cat.cities[ci].clone();
            let houses = parser.get_street_houses(&city_name, &street_name)?;
            match house {
                None => {
                    println!(
                        "{}, {} — будинків: {}",
                        city_name,
                        street_name,
                        houses.houses.len()
                    );
                    for h in houses.sorted_houses() {
                        println!(
                            "  {} → {}",
                            h,
                            render::groups_label(&houses.houses[h].groups)
                        );
                    }
                }
                Some(h) => {
                    let key_name = houses
                        .find_house(&h)
                        .ok_or_else(|| anyhow!("Будинок '{}' не знайдено", h))?
                        .clone();
                    let key = AddressKey::new(&city_name, &street_name, &key_name);
                    let info = &houses.houses[&key_name];
                    println!(
                        "{}",
                        render::render_house(&Plain, &key, info, &houses.update_timestamp, None)
                    );
                    for g in &info.groups {
                        if let Ok(data) = parser.get_group_schedule(g) {
                            println!(
                                "{}",
                                render::render_group_schedule(
                                    &Plain,
                                    &data,
                                    &data.group_name,
                                    &data.update_time,
                                    "0000-00-00"
                                )
                            );
                        }
                    }
                }
            }
        }

        Commands::AllGroups => {
            let all = parser.get_all_schedules()?;
            let mut ids: Vec<String> = all.keys().cloned().collect();
            groups::sort_groups(&mut ids);
            println!("Отримано графіки для {} черг одним запитом:", ids.len());
            for g in ids {
                let data = &all[&g];
                println!(
                    "• {} ({} днів, оновлено: {})",
                    data.group_name,
                    data.schedules.len(),
                    data.update_time
                );
            }
        }

        Commands::ListCities { filter } => {
            let cities = parser.list_cities()?;
            let filtered: Vec<_> = match &filter {
                Some(f) => cities
                    .iter()
                    .filter(|c| c.to_lowercase().contains(&f.to_lowercase()))
                    .collect(),
                None => cities.iter().collect(),
            };
            println!("Населені пункти ({}):", filtered.len());
            for city in filtered {
                println!("  • {}", city);
            }
        }

        Commands::ListStreets { city, filter } => {
            let cities = parser.list_cities()?;
            let name = cities
                .iter()
                .find(|c| **c == city)
                .cloned()
                .or_else(|| {
                    let map = cities.iter().map(|c| (c.clone(), vec![])).collect();
                    let cat = StreetCatalog::new(&map, String::new());
                    cat.search_cities(&city, 1)
                        .first()
                        .map(|&i| cat.cities[i].clone())
                })
                .ok_or_else(|| anyhow!("Населений пункт '{}' не знайдено", city))?;
            let streets = parser.list_streets(&name)?;
            let filtered: Vec<_> = match &filter {
                Some(f) => streets
                    .iter()
                    .filter(|s| s.to_lowercase().contains(&f.to_lowercase()))
                    .collect(),
                None => streets.iter().collect(),
            };
            println!("Вулиці в {} ({}):", name, filtered.len());
            for street in filtered {
                println!("  • {}", street);
            }
        }

        Commands::TestBypass => test_bypass_methods()?,
    }

    Ok(())
}
