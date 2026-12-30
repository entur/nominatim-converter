use crate::common::category::*;
use crate::common::country::Country;
use crate::common::extra::Extra;
use crate::common::geo;
use crate::common::importance::ImportanceCalculator;
use crate::common::text::join_osm_values;
use crate::common::usage::UsageBoost;
use crate::common::text::titleize;
use crate::config::{Config, MatrikkelConfig};
use crate::target::json_writer::JsonWriter;
use crate::target::nominatim_id::as_place_id;
use crate::target::nominatim_place::*;
use std::collections::HashMap;
use std::path::Path;

use super::parse::*;

/// Convert Kartverket Matrikkel CSV to Nominatim NDJSON in two passes:
/// 1. Addresses: one entry per address row
/// 2. Streets: one entry per unique (street name, municipality) pair, with the centroid
///    averaged from all addresses on that street.
///
/// The optional `stedsnavn_gml` provides a kommune→fylke mapping so addresses can
/// include county (fylke) information. Without it, county fields are omitted.
pub fn convert_all(
    config: &Config,
    input: &Path,
    output: &Path,
    is_appending: bool,
    stedsnavn_gml: Option<&Path>,
    usage: &UsageBoost,
) -> Result<usize, Box<dyn std::error::Error>> {
    let matrikkel = config.matrikkel.as_ref().ok_or("config is missing the required `matrikkel` section")?;
    let importance_calc = ImportanceCalculator::new(usage);
    let kommune_mapping = if let Some(gml_path) = stedsnavn_gml {
        build_kommune_mapping(gml_path)?
    } else {
        HashMap::new()
    };

    let all_addresses = parse_csv(input)?;

    // Pass 1: stream addresses to output
    let mut writer = JsonWriter::open(output, is_appending)?;
    let mut street_groups: HashMap<(String, String), StreetAgg> = HashMap::new();

    for addr in &all_addresses {
        let place = convert_address(addr, matrikkel, &importance_calc, &kommune_mapping);
        writer.write_entry(&place)?;

        // Simultaneously build street aggregation for Pass 2
        if let Some(name) = &addr.adressenavn {
            let key = (name.clone(), addr.kommunenummer.clone().unwrap_or_default());
            let agg = street_groups.entry(key).or_insert_with(|| StreetAgg {
                representative: addr.clone(),
                sum_ost: 0.0, sum_nord: 0.0,
                min_ost: f64::INFINITY, max_ost: f64::NEG_INFINITY,
                min_nord: f64::INFINITY, max_nord: f64::NEG_INFINITY,
                count: 0,
            });
            agg.sum_ost += addr.ost;
            agg.sum_nord += addr.nord;
            agg.min_ost = agg.min_ost.min(addr.ost);
            agg.max_ost = agg.max_ost.max(addr.ost);
            agg.min_nord = agg.min_nord.min(addr.nord);
            agg.max_nord = agg.max_nord.max(addr.nord);
            agg.count += 1;
        }
    }

    // Pass 2: stream streets to output
    for agg in street_groups.values() {
        let place = convert_street(agg, matrikkel, &importance_calc, &kommune_mapping);
        writer.write_entry(&place)?;
    }

    Ok(writer.count())
}

/// County (fylke) and locality fields derived from an address's kommunenummer:
/// the GIDs plus the titleized fylke name. County fields are None when the
/// kommune is missing from the mapping (e.g. no stedsnavn GML provided).
struct KommuneFields {
    county_gid: Option<String>,
    locality_gid: Option<String>,
    fylkesnavn: Option<String>,
}

fn kommune_fields(
    kommunenummer: Option<&String>,
    kommune_mapping: &HashMap<String, KommuneInfo>,
) -> KommuneFields {
    let info = kommunenummer.and_then(|k| kommune_mapping.get(k));
    KommuneFields {
        county_gid: info.map(|i| format!("KVE:TopographicPlace:{}", i.fylkesnummer)),
        locality_gid: kommunenummer.map(|k| format!("KVE:TopographicPlace:{k}")),
        fylkesnavn: info.map(|i| titleize(&i.fylkesnavn)),
    }
}

fn convert_address(
    addr: &MatrikkelAdresse,
    matrikkel: &MatrikkelConfig,
    importance_calc: &ImportanceCalculator,
    kommune_mapping: &HashMap<String, KommuneInfo>,
) -> NominatimPlace {
    let coord = geo::convert_utm33_to_lat_lon(addr.ost, addr.nord);
    let country = geo::get_country(&coord).unwrap_or_else(Country::no);
    let KommuneFields { county_gid, locality_gid, fylkesnavn } =
        kommune_fields(addr.kommunenummer.as_ref(), kommune_mapping);

    let visible_cats = vec![
        LEGACY_SOURCE_OPENADDRESSES.to_string(),
        LEGACY_LAYER_ADDRESS.to_string(),
        "legacy.category.vegadresse".to_string(),
    ];
    let id = format!("KVE:PostalAddress:{}", addr.lokalid);

    let id_cat = as_category(&id);

    let mut indexed_cats = visible_cats.clone();
    indexed_cats.push(SOURCE_ADRESSE.to_string());
    indexed_cats.push(LAYER_ADDRESS.to_string());
    indexed_cats.push(format!("{COUNTRY_PREFIX}{}", country.alpha2));
    indexed_cats.push(id_cat);
    if let Some(gid) = &county_gid { indexed_cats.push(county_ids_category(gid)); }
    if let Some(gid) = &locality_gid { indexed_cats.push(locality_ids_category(gid)); }

    let housenumber = match (&addr.nummer, &addr.bokstav) {
        (Some(n), Some(b)) => Some(format!("{n}{b}")),
        (Some(n), None) => Some(n.clone()),
        _ => None,
    };

    let importance = RawNumber::from_f64_6dp(
        importance_calc.calculate_importance_for(&id, matrikkel.address_popularity)
    );

    NominatimPlace {
        type_: "Place".to_string(),
        content: vec![PlaceContent {
            place_id: as_place_id(&id),
            object_type: "N".to_string(),
            object_id: 0,
            categories: indexed_cats,
            rank_address: matrikkel.rank_address,
            importance,
            parent_place_id: Some(0),
            name: None, // addresses are "nameless"
            housenumber,
            address: Address {
                street: addr.adressenavn.clone(),
                city: Some(titleize(&addr.poststed)),
                county: fylkesnavn,
                ..Default::default()
            },
            postcode: addr.postnummer.clone(),
            country_code: Some(country.alpha2.clone()),
            centroid: coord.centroid(),
            bbox: coord.bbox(),
            extra: Extra {
                id: Some(id.to_string()),
                source: Some("kartverket-matrikkelenadresse".to_string()),
                accuracy: Some("point".to_string()),
                country_a: Some(country.alpha3),
                county_gid,
                locality: addr.kommunenavn.as_ref().map(|n| titleize(n)),
                locality_gid,
                borough: addr.grunnkretsnavn.as_ref().map(|n| titleize(n)),
                borough_gid: addr.grunnkretsnummer.as_ref().map(|n| format!("KVE:Borough:{n}")),
                tags: join_osm_values(&visible_cats),
                alt_name: addr.adressetilleggsnavn.clone(),
                ..Default::default()
            },
        }],
    }
}

fn convert_street(
    agg: &StreetAgg,
    matrikkel: &MatrikkelConfig,
    importance_calc: &ImportanceCalculator,
    kommune_mapping: &HashMap<String, KommuneInfo>,
) -> NominatimPlace {
    let addr = &agg.representative;
    let coord = geo::convert_utm33_to_lat_lon(agg.sum_ost / agg.count as f64, agg.sum_nord / agg.count as f64);
    let country = geo::get_country(&coord).unwrap_or_else(Country::no);
    // Real extent over the street's address points (Photon serves it as a
    // per-feature `extent`; zero-area boxes from single-address streets are
    // skipped at index time). Only the SW/NE diagonal is converted from UTM;
    // grid rotation (meridian convergence) means the true geographic extent can
    // exceed this box slightly - negligible at street scale, an exact extent
    // would need all four corners.
    let sw = geo::convert_utm33_to_lat_lon(agg.min_ost, agg.min_nord);
    let ne = geo::convert_utm33_to_lat_lon(agg.max_ost, agg.max_nord);
    let bbox = vec![
        sw.lon.min(ne.lon), sw.lat.min(ne.lat),
        sw.lon.max(ne.lon), sw.lat.max(ne.lat),
    ];
    let street_name = addr.adressenavn.as_deref().unwrap_or("");
    let alt_name = addr.adressetilleggsnavn.clone().filter(|n| n != street_name);
    let id = format!("KVE:TopographicPlace:{}-{street_name}", addr.kommunenummer.as_deref().unwrap_or(""));

    let KommuneFields { county_gid, locality_gid, fylkesnavn } =
        kommune_fields(addr.kommunenummer.as_ref(), kommune_mapping);

    let visible_cats = vec![
        LEGACY_SOURCE_WHOSONFIRST.to_string(),
        LEGACY_LAYER_ADDRESS.to_string(),
        "legacy.category.street".to_string(),
    ];
    let mut indexed_cats = visible_cats.clone();
    indexed_cats.push(SOURCE_ADRESSE.to_string());
    indexed_cats.push(LAYER_STREET.to_string());
    indexed_cats.push(format!("{COUNTRY_PREFIX}{}", country.alpha2));
    indexed_cats.push(as_category(&id));
    if let Some(gid) = &county_gid { indexed_cats.push(county_ids_category(gid)); }
    if let Some(gid) = &locality_gid { indexed_cats.push(locality_ids_category(gid)); }

    let importance = RawNumber::from_f64_6dp(
        importance_calc.calculate_importance_for(&id, matrikkel.street_popularity)
    );

    NominatimPlace {
        type_: "Place".to_string(),
        content: vec![PlaceContent {
            place_id: as_place_id(&id),
            object_type: "N".to_string(),
            object_id: 0,
            categories: indexed_cats,
            rank_address: matrikkel.rank_address,
            importance,
            parent_place_id: Some(0),
            name: Some(Name {
                name: Some(street_name.to_string()),
                name_en: None,
                alt_name: alt_name.clone(),
            }),
            housenumber: None,
            address: Address {
                street: addr.adressenavn.clone(),
                city: Some(titleize(&addr.poststed)),
                county: fylkesnavn,
                ..Default::default()
            },
            postcode: None,
            country_code: Some(country.alpha2.clone()),
            centroid: coord.centroid(),
            bbox,
            extra: Extra {
                id: Some(id.clone()),
                source: Some("kartverket-matrikkelenadresse".to_string()),
                accuracy: Some("point".to_string()),
                country_a: Some(country.alpha3),
                county_gid,
                locality: addr.kommunenavn.as_ref().map(|n| titleize(n)),
                locality_gid,
                borough: addr.grunnkretsnavn.as_ref().map(|n| titleize(n)),
                borough_gid: addr.grunnkretsnummer.as_ref().map(|n| format!("KVE:Borough:{n}")),
                tags: join_osm_values(&visible_cats),
                alt_name,
                ..Default::default()
            },
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::test_helpers::{test_config, test_data_path};

    fn convert_and_read(suffix: &str, stedsnavn_gml: Option<&Path>) -> Vec<String> {
        let config = test_config();
        let input = test_data_path("Basisdata_3420_Elverum_25833_MatrikkelenAdresse.csv");
        let output = std::env::temp_dir().join(format!("test_matrikkel_{suffix}.ndjson"));
        convert_all(&config, &input, &output, false, stedsnavn_gml, &UsageBoost::empty()).unwrap();
        let lines: Vec<String> = std::fs::read_to_string(&output).unwrap()
            .lines().map(String::from).collect();
        let _ = std::fs::remove_file(&output);
        lines
    }

    fn find_place_line<'a>(lines: &'a [String], id: &str) -> Option<&'a String> {
        lines.iter().find(|l| l.contains(&format!("\"{id}\"")))
    }

    #[test]
    fn converts_csv_to_nominatim_json() {
        let lines = convert_and_read("basic", None);
        assert!(lines.len() > 1);

        let target = find_place_line(&lines, "KVE:PostalAddress:225678815").expect("Should find address 225678815");
        let place: serde_json::Value = serde_json::from_str(target).unwrap();
        let content = &place["content"][0];
        let extra = &content["extra"];

        assert_eq!(extra["id"].as_str().unwrap(), "KVE:PostalAddress:225678815");
        assert_eq!(extra["source"].as_str().unwrap(), "kartverket-matrikkelenadresse");
        assert_eq!(extra["accuracy"].as_str().unwrap(), "point");
        assert_eq!(extra["country_a"].as_str().unwrap(), "NOR");
        assert_eq!(extra["locality"].as_str().unwrap(), "Elverum");
        assert_eq!(extra["locality_gid"].as_str().unwrap(), "KVE:TopographicPlace:3420");
        assert_eq!(extra["borough"].as_str().unwrap(), "Grindalsmoen");
        assert_eq!(extra["borough_gid"].as_str().unwrap(), "KVE:Borough:34200205");

        assert_eq!(content["housenumber"].as_str().unwrap(), "1A");
        assert_eq!(content["address"]["street"].as_str().unwrap(), "Ildervegen");
        assert_eq!(content["postcode"].as_str().unwrap(), "2406");
        assert!(content["name"].is_null(), "Name should be null for addresses");

        let centroid = content["centroid"].as_array().unwrap();
        assert_eq!(centroid.len(), 2);
        // UTM33 (311612.78, 6755767.45) should convert to approx (11.527, 60.892)
        let lon = centroid[0].as_f64().unwrap();
        let lat = centroid[1].as_f64().unwrap();
        assert!((lon - 11.527).abs() < 0.01, "lon: {lon}");
        assert!((lat - 60.892).abs() < 0.01, "lat: {lat}");
    }

    #[test]
    fn county_populated_when_stedsnavn_gml_provided() {
        let gml = test_data_path("Basisdata_3420_Elverum_25833_Stedsnavn_GML.gml");
        let lines = convert_and_read("with_county", Some(&gml));

        let target = find_place_line(&lines, "KVE:PostalAddress:225678815").expect("Should find address 225678815");
        let place: serde_json::Value = serde_json::from_str(target).unwrap();
        let county = place["content"][0]["address"]["county"].as_str();
        assert_eq!(county, Some("Innlandet"), "County should be Innlandet for Elverum");
    }

    #[test]
    fn generates_both_address_and_street_entries() {
        let lines = convert_and_read("both", None);
        let address_entries: Vec<&String> = lines.iter()
            .filter(|l| l.contains(&format!("\"{LAYER_ADDRESS}\""))).collect();
        let street_entries: Vec<&String> = lines.iter()
            .filter(|l| l.contains(&format!("\"{LAYER_STREET}\""))).collect();
        assert!(!address_entries.is_empty(), "Should have address entries");
        assert!(!street_entries.is_empty(), "Should have street entries");
    }

    #[test]
    fn multi_address_streets_get_a_real_extent() {
        let lines = convert_and_read("street_bbox", None);
        // At least one street with more than one address must have a non-degenerate
        // bbox [minLon, minLat, maxLon, maxLat] that contains its centroid.
        let with_extent = lines.iter()
            .filter(|l| l.contains(&format!("\"{LAYER_STREET}\"")))
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|place| {
                let bbox = &place["content"][0]["bbox"];
                bbox.is_array() && bbox[0].as_f64() < bbox[2].as_f64()
            })
            .expect("at least one street should have a non-degenerate bbox");
        let content = &with_extent["content"][0];
        let bbox: Vec<f64> = content["bbox"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        let centroid: Vec<f64> = content["centroid"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        assert!(bbox[1] < bbox[3], "minLat < maxLat: {bbox:?}");
        assert!(bbox[0] <= centroid[0] && centroid[0] <= bbox[2], "centroid lon inside bbox");
        assert!(bbox[1] <= centroid[1] && centroid[1] <= bbox[3], "centroid lat inside bbox");
    }

    #[test]
    fn street_alt_name_skips_own_name() {
        let config = test_config();
        let usage = UsageBoost::empty();
        let importance_calc = ImportanceCalculator::new(&usage);
        let street = |tilleggsnavn: &str| {
            let addr = MatrikkelAdresse {
                lokalid: "1".to_string(),
                kommunenummer: Some("3420".to_string()),
                kommunenavn: Some("Elverum".to_string()),
                adressetilleggsnavn: Some(tilleggsnavn.to_string()),
                adressenavn: Some("Teigane".to_string()),
                nummer: Some("1".to_string()),
                bokstav: None,
                nord: 6755767.45,
                ost: 311612.78,
                postnummer: Some("2406".to_string()),
                poststed: "ELVERUM".to_string(),
                grunnkretsnummer: None,
                grunnkretsnavn: None,
            };
            let agg = StreetAgg {
                sum_ost: addr.ost, sum_nord: addr.nord,
                min_ost: addr.ost, max_ost: addr.ost, min_nord: addr.nord, max_nord: addr.nord,
                count: 1, representative: addr,
            };
            let place = convert_street(&agg, config.matrikkel.as_ref().unwrap(), &importance_calc, &HashMap::new());
            let content = &place.content[0];
            (content.name.as_ref().unwrap().alt_name.clone(), content.extra.alt_name.clone())
        };
        assert_eq!(street("Teigane"), (None, None));
        let other = Some("Teigen gard".to_string());
        assert_eq!(street("Teigen gard"), (other.clone(), other));
    }

    #[test]
    fn streets_have_ildervegen() {
        let lines = convert_and_read("streets", None);
        let entries_with_ildervegen: Vec<&String> = lines.iter()
            .filter(|l| l.contains("Ildervegen")).collect();
        assert!(!entries_with_ildervegen.is_empty());
    }

    #[test]
    fn address_entries_have_correct_categories() {
        let lines = convert_and_read("cats", None);
        let target = find_place_line(&lines, "KVE:PostalAddress:225678815").unwrap();
        let place: serde_json::Value = serde_json::from_str(target).unwrap();
        let cats: Vec<String> = place["content"][0]["categories"].as_array().unwrap()
            .iter().map(|v| v.as_str().unwrap().to_string()).collect();
        assert!(cats.iter().any(|c| c.contains("address")));
        assert!(cats.iter().any(|c| c.contains("source.kartverket.matrikkelenadresse")));
    }

    #[test]
    fn all_entries_have_valid_categories() {
        let lines = convert_and_read("allcats", None);
        for line in lines.iter().filter(|l| l.contains("\"Place\"")) {
            let place: serde_json::Value = serde_json::from_str(line).unwrap();
            let cats = place["content"][0]["categories"].as_array().unwrap();
            assert!(!cats.is_empty());
        }
    }

    #[test]
    fn all_addresses_have_valid_coordinates() {
        let lines = convert_and_read("coords", None);
        for line in lines.iter().filter(|l| l.contains("\"Place\"")) {
            let place: serde_json::Value = serde_json::from_str(line).unwrap();
            let centroid = place["content"][0]["centroid"].as_array().unwrap();
            assert_eq!(centroid.len(), 2);
            let lon = centroid[0].as_f64().unwrap();
            let lat = centroid[1].as_f64().unwrap();
            assert!((-180.0..=180.0).contains(&lon), "Invalid lon: {lon}");
            assert!((-90.0..=90.0).contains(&lat), "Invalid lat: {lat}");
        }
    }

    #[test]
    fn addresses_have_proper_importance_values() {
        let lines = convert_and_read("imp", None);
        for line in lines.iter().filter(|l| l.contains("\"Place\"")) {
            let place: serde_json::Value = serde_json::from_str(line).unwrap();
            let imp = place["content"][0]["importance"].as_f64().unwrap();
            assert!(imp > 0.0, "Importance should be positive");
            assert!(imp <= 1.0, "Importance should not exceed 1.0");
        }
    }

    #[test]
    fn addresses_with_letters_have_combined_housenumber() {
        let lines = convert_and_read("hn", None);
        let target = find_place_line(&lines, "KVE:PostalAddress:225678815").unwrap();
        let place: serde_json::Value = serde_json::from_str(target).unwrap();
        assert_eq!(place["content"][0]["housenumber"].as_str().unwrap(), "1A");
    }

    #[test]
    fn addresses_have_county_gid_in_categories() {
        let gml = test_data_path("Basisdata_3420_Elverum_25833_Stedsnavn_GML.gml");
        let lines = convert_and_read("gid", Some(&gml));
        assert!(lines.iter().any(|l| l.contains("county_gid.KVE.TopographicPlace.")));
    }

    #[test]
    fn matrikkel_popularity_returns_expected_values() {
        let config = test_config();
        assert_eq!(config.matrikkel.as_ref().unwrap().address_popularity, 20.0);
        assert_eq!(config.matrikkel.as_ref().unwrap().street_popularity, 20.0);
    }
}
