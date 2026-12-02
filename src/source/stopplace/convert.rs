use crate::common::category::*;
use crate::common::coordinate::Coordinate;
use crate::common::country::Country;
use crate::common::extra::Extra;
use crate::common::geo;
use crate::common::importance::{ImportanceCalculator, IMPORTANCE_FLOOR};
use crate::common::text::{join_osm_values, OSM_TAG_SEPARATOR};
use crate::common::translator;
use crate::common::usage::UsageBoost;
use crate::config::{Config, StopPlaceConfig};
use crate::target::json_writer::JsonWriter;
use crate::target::nominatim_id::as_place_id;
use crate::target::nominatim_place::*;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Importance floor for secondary GoSPs (see `overlapping_secondaries`). Must be strictly positive: Photon
/// adds importance to the document score after wrapping the query in a `function_score` with
/// `boostMode=Sum`. Empirically, a negative importance can drive the combined score below zero,
/// at which point Lucene clamps it and the document disappears from results. The actual
/// assigned value is `max(SECONDARY_GOSP_IMPORTANCE, IMPORTANCE_FLOOR)` so the
/// `[floor, 1.0]` invariant always holds even if floor is raised above 0.001.
const SECONDARY_GOSP_IMPORTANCE: f64 = 0.001;

/// Cap on non-secondary GoSP importance. Member popularities are multiplied
/// (`calculate_gosp_popularity`), so any busy hub saturates to 1.0 and the group outranks an exact
/// match on its own member stop ("Oslo" over "Oslo bussterminal"). Capping just below that keeps
/// the member match winning while the group still tops bare-name/typo queries. Empirically tuned;
/// the viable band is tight (~0.88-0.96), so re-check the `oslo`/`olso` acceptance tests if changed.
const GOSP_IMPORTANCE_CAP: f64 = 0.92;

/// With `liftHubs`, hub members of a group gain this, capped this far below the group. It equals
/// Photon's exact-over-prefix name bonus, so "Bergen stasjon" (0.53) can beat exact "Berge" stops (0.08).
const HUB_BOOST: f64 = 0.2;
const HUB_STOP_TYPES: [&str; 2] = ["railStation", "busStation"];

use super::popularity::{calculate_stop_popularity, popularity_with, stop_factors};
use super::registers::{fold, SkipSet, StopPoint};
use super::xml::*;

pub fn convert_all(
    config: &Config,
    input: &Path,
    output: &Path,
    is_appending: bool,
    usage: &UsageBoost,
    skip: &SkipSet,
) -> Result<usize, Box<dyn std::error::Error>> {
    let stop_place = config.stop_place.as_ref().ok_or("config is missing the required `stopPlace` section")?;
    let xml = std::fs::read_to_string(input)?;
    let result = parse_netex(&xml)?;
    if let Some(w) = no_fare_zones_warning(&result) { eprintln!("{w}"); }
    let importance_calc = ImportanceCalculator::new(usage).with_country_factors(&config.country_importance_factors);

    let child_stops = child_stops(&result);

    // Calculate popularities. The optional usage boost nudges popular stops upward;
    // member boosts reach GoSPs through the member-product propagation, and
    // `convert_gosp` additionally applies the group's own usage entry, so GoSP
    // ranking survives single-member churn in the stop place register.
    let stop_popularities: HashMap<String, i64> = result.stop_places.iter().map(|sp| {
        let children = child_stops.get(sp.id.as_str()).map(Vec::as_slice).unwrap_or_default();
        let own = stop_factors(stop_place, sp, children, usage.factor(&sp.id));
        let factors = skip.carried_factors.get(&sp.id).map_or(own, |c| own.max(*c));
        (sp.id.clone(), popularity_with(stop_place, sp, children, factors))
    }).collect();

    // Groups of stop places, except those whose members are all skipped, none for a stop
    // in another register
    let groups: Vec<(&GroupOfStopPlacesXml, f64)> = result.groups.iter()
        .filter(|gosp| {
            let members = gosp_members(gosp);
            members.is_empty() || !members.iter().all(|m| skip.contains(&m.ref_) && !skip.replaced.contains(&m.ref_))
        })
        .map(|gosp| (gosp, gosp_importance(&importance_calc, gosp, &stop_popularities)))
        .collect();
    let secondaries = overlapping_secondaries(&groups);
    log_secondaries(&secondaries);
    let hub_caps = if stop_place.group_of_stop_places.lift_hubs {
        hub_caps(&importance_calc, &groups, &secondaries, &stop_popularities)
    } else {
        HashMap::new()
    };
    let mut lifted = 0;

    let mut entries = Vec::new();

    // Convert stop places. Skipped stops still shape their parents and groups above.
    for sp in result.stop_places.iter().filter(|sp| !skip.contains(&sp.id)) {
        let pop = stop_popularities.get(&sp.id).copied().unwrap_or(0);
        let children = child_stops.get(sp.id.as_str()).map(Vec::as_slice).unwrap_or_default();

        let hub_cap = hub_caps.get(sp.id.as_str()).copied().filter(|_| is_hub(sp, children));
        lifted += usize::from(hub_cap.is_some());

        if let Some(entry) = convert_stop_place(
            stop_place, &importance_calc, sp, &result.topo_places,
            &result.fare_zone_authorities, pop, children, skip, hub_cap,
        ) {
            entries.push(entry);
        }
    }
    if stop_place.group_of_stop_places.lift_hubs {
        eprintln!("Lifted {lifted} hub stops of stop place groups");
    }

    let stop_by_id: HashMap<&str, &StopPlaceXml> =
        result.stop_places.iter().map(|sp| (sp.id.as_str(), sp)).collect();

    for &(gosp, _) in &groups {
        let is_secondary = secondaries.contains_key(gosp.id.as_str());
        if let Some(entry) = convert_gosp(
            stop_place, &importance_calc, gosp, &result.topo_places,
            &stop_popularities, &stop_by_id, is_secondary,
        ) {
            entries.push(entry);
        }
    }

    let count = JsonWriter::export(&entries, output, is_appending)?;
    Ok(count)
}

/// A stop's fare zones from NSR's `:FareZone:` refs, plus every zone its children are in.
/// Without the union a multimodal parent can miss zones its children sit in, and since the
/// proxy defaults to `multimodal=parent`, a zone filter then hides the hub.
fn stop_fare_zones(
    sp: &StopPlaceXml,
    children: &[&StopPlaceXml],
    authorities: &HashMap<String, String>,
) -> StopFareZones {
    let ids: Vec<String> = std::iter::once(sp).chain(children.iter().copied())
        .flat_map(fare_zone_refs)
        .map(String::from)
        .collect();
    let authorities = ids.iter().filter_map(|id| authorities.get(id).cloned()).collect();
    let mut zones = StopFareZones { ids, authorities };
    zones.sort_dedup();
    zones
}

/// Sweden and Denmark carry no `:FareZone:` refs; for Norway it means NSR stopped carrying them.
fn no_fare_zones_warning(parsed: &ParseResult) -> Option<String> {
    let none = !parsed.stop_places.iter().any(|sp| fare_zone_refs(sp).next().is_some());
    none.then(|| format!("warning: no :FareZone: refs in {} stop places; the index has no fare zones",
                         parsed.stop_places.len()))
}

fn gosp_members(gosp: &GroupOfStopPlacesXml) -> &[RefAttr] {
    gosp.members.as_ref().map_or(&[][..], |m| &m.refs)
}

/// Groups sharing a member stop describe one place, either listed twice (Tønsberg) or split
/// into overlapping groups (Bergen). Each such cluster keeps its strongest group; the others
/// are returned, mapped to the group they yield to. Ties go to more members, then the lower id.
/// Groups `convert_gosp` drops (no name or centroid) stay out, so they can't demote the rest.
fn overlapping_secondaries<'a>(
    groups: &[(&'a GroupOfStopPlacesXml, f64)],
) -> HashMap<&'a str, &'a GroupOfStopPlacesXml> {
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let mut parent: Vec<usize> = (0..groups.len()).collect();
    let mut first_group_of: HashMap<&str, usize> = HashMap::new();
    for (i, (gosp, _)) in groups.iter().enumerate() {
        if !is_convertible(gosp) {
            continue;
        }
        for m in gosp_members(gosp) {
            match first_group_of.get(m.ref_.as_str()) {
                Some(&j) => {
                    let (a, b) = (root(&mut parent, i), root(&mut parent, j));
                    parent[a] = b;
                }
                None => { first_group_of.insert(&m.ref_, i); }
            }
        }
    }

    let mut clusters: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..groups.len() {
        clusters.entry(root(&mut parent, i)).or_default().push(i);
    }
    let id_number = |g: &GroupOfStopPlacesXml| g.id.rsplit(':').next().and_then(|n| n.parse::<u64>().ok());
    let stronger = |a: usize, b: usize| {
        let ((ga, ia), (gb, ib)) = (groups[a], groups[b]);
        ia.total_cmp(&ib)
            .then(gosp_members(ga).len().cmp(&gosp_members(gb).len()))
            .then(id_number(gb).cmp(&id_number(ga)))
    };

    let mut secondaries = HashMap::new();
    for cluster in clusters.into_values().filter(|c| c.len() > 1) {
        let kept = cluster.iter().copied().max_by(|&a, &b| stronger(a, b)).expect("non-empty cluster");
        for i in cluster.into_iter().filter(|&i| i != kept) {
            secondaries.insert(groups[i].0.id.as_str(), groups[kept].0);
        }
    }
    secondaries
}

/// Log the overlap demotions to stderr. No effect on the NDJSON output.
fn log_secondaries(secondaries: &HashMap<&str, &GroupOfStopPlacesXml>) {
    let mut lines: Vec<_> = secondaries.iter().collect();
    lines.sort_by_key(|(id, _)| **id);
    for (id, kept) in lines {
        eprintln!("Demoting GoSP {id}: shares member stops with {} \"{}\"", kept.id, kept.name.as_deref().unwrap_or(""));
    }
}

/// A stop place's role in the parent-child hierarchy. Drives the source category, the
/// `multimodal.*`/`source.nsr.*` categories, and the `extra.stop_place_role` response field.
#[derive(Debug, PartialEq)]
enum StopPlaceRole {
    Child,
    Parent,
    Standalone,
}

impl StopPlaceRole {
    /// Canonical role name: the wire value of `extra.stop_place_role` and the `source.nsr.*`
    /// suffix. Must match the proxy's `V3Result.StopPlaceRole` enum names.
    fn as_str(&self) -> &'static str {
        match self {
            StopPlaceRole::Parent => "parent",
            StopPlaceRole::Child => "child",
            StopPlaceRole::Standalone => "standalone",
        }
    }
}

/// The register an id belongs to, by its codespace: `nsr` for `NSR:StopPlace:1`, `ssr` for SSR's.
pub(crate) fn register(id: &str) -> String {
    id.split(':').next().unwrap_or(id).to_ascii_lowercase()
}

/// Parent id -> its child stop places, in document order. A parent's types, weighting and names
/// are derived from them.
fn child_stops(result: &ParseResult) -> HashMap<&str, Vec<&StopPlaceXml>> {
    let mut children: HashMap<&str, Vec<&StopPlaceXml>> = HashMap::new();
    for sp in &result.stop_places {
        if let Some(parent) = &sp.parent_site_ref {
            children.entry(parent.ref_.as_str()).or_default().push(sp);
        }
    }
    children
}

/// The stop places `convert_stop_place` emits; they need a centroid and a name.
pub(crate) fn convertible_points(result: &ParseResult, stop_place: &StopPlaceConfig, usage: &UsageBoost) -> Vec<StopPoint> {
    let child_stops = child_stops(result);
    result.stop_places.iter()
        .filter_map(|sp| {
            let name = sp.name.as_deref()?;
            let c = sp.centroid.as_ref()?;
            let children = child_stops.get(sp.id.as_str()).map(Vec::as_slice).unwrap_or_default();
            let mut modes: Vec<String> = sp.transport_mode.iter()
                .chain(children.iter().filter_map(|c| c.transport_mode.as_ref()))
                .cloned()
                .collect();
            dedup_preserve_order(&mut modes);
            let names: Vec<String> = std::iter::once(name.to_string()).chain(alt_stop_names(sp, name, None)).collect();
            let mut indexed: Vec<String> = std::iter::once(name.to_string())
                .chain(build_stop_alt_names(sp, name, children, &HashMap::new()))
                .map(|n| fold(&n))
                .collect();
            dedup_preserve_order(&mut indexed);
            let usage_boost = usage.factor(&sp.id);
            Some(StopPoint {
                id: sp.id.clone(),
                coord: Coordinate::new(c.location.latitude, c.location.longitude),
                parent: sp.parent_site_ref.as_ref().map(|p| p.ref_.clone()),
                modes,
                names,
                indexed,
                factors: stop_factors(stop_place, sp, children, usage_boost),
                popularity: calculate_stop_popularity(stop_place, sp, children, usage_boost),
            })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn convert_stop_place(
    stop_place: &StopPlaceConfig,
    importance_calc: &ImportanceCalculator,
    sp: &StopPlaceXml,
    topo_places: &HashMap<String, TopographicPlaceXml>,
    fare_zone_authorities: &HashMap<String, String>,
    popularity: i64,
    child_stops: &[&StopPlaceXml],
    skip: &SkipSet,
    hub_cap: Option<f64>,
) -> Option<NominatimPlace> {
    let centroid_xml = sp.centroid.as_ref()?;
    let coord = Coordinate::new(centroid_xml.location.latitude, centroid_xml.location.longitude);
    let sp_name = sp.name.as_deref()?;

    let geography = resolve_stop_geography(sp, topo_places);
    let country = determine_country(topo_places, sp, &coord);
    let child_types: Vec<&str> =
        child_stops.iter().filter_map(|c| c.stop_place_type.as_deref()).collect();
    let own = importance_calc.calculate_importance(popularity as f64);
    let lifted = hub_cap.map_or(own, |cap| own.max((own + HUB_BOOST).min(cap)));
    let importance = RawNumber::from_f64_6dp(importance_calc.apply_country_factor(lifted, Some(&country)));
    // A child whose parent is skipped stands alone; as a child it would be hidden by default.
    let has_parent = sp.parent_site_ref.as_ref().is_some_and(|p| !skip.contains(&p.ref_));
    let role = classify_role(&child_types, has_parent);

    let inferred_types: Vec<String> = child_types
        .iter()
        .map(|t| t.to_string())
        .chain(sp.stop_place_type.iter().cloned())
        .collect();

    let zones = stop_fare_zones(sp, child_stops, fare_zone_authorities);

    let StopCategories { visible: visible_cats, indexed: indexed_cats } = build_stop_categories(
        sp, &role, &inferred_types, &country, &geography, &zones,
    );

    let alt_names = build_stop_alt_names(sp, sp_name, child_stops, &skip.carried_names);
    let visible_alt: Vec<String> = alt_stop_names(sp, sp_name, Some("label"));

    let entry = NominatimPlace {
        type_: "Place".to_string(),
        content: vec![PlaceContent {
            place_id: as_place_id(&sp.id),
            object_type: "N".to_string(),
            object_id: 0,
            categories: indexed_cats,
            rank_address: stop_place.rank_address,
            importance,
            parent_place_id: Some(0),
            name: Some(Name {
                name: Some(sp_name.to_string()),
                name_en: None,
                alt_name: join_osm_values(&alt_names),
            }),
            address: Address {
                city: geography.locality.clone(),
                county: geography.county.clone(),
                ..Default::default()
            },
            housenumber: None,
            postcode: None,
            country_code: Some(country.alpha2.clone()),
            centroid: coord.centroid(),
            bbox: coord.bbox(),
            extra: build_stop_extra(
                sp, &role, &country, &geography, &visible_alt, &visible_cats, &inferred_types,
                child_stops, &zones,
            ),
        }],
    };
    Some(entry)
}

/// Determine role: has children → Parent, else references a parent → Child, else Standalone.
/// Children win over a parent ref; NSR's hierarchy is single-level, so a node shouldn't be both.
fn classify_role(child_types: &[&str], has_parent: bool) -> StopPlaceRole {
    if !child_types.is_empty() {
        StopPlaceRole::Parent
    } else if has_parent {
        StopPlaceRole::Child
    } else {
        StopPlaceRole::Standalone
    }
}

/// Locality/county names and GIDs resolved from a stop place's TopographicPlaceRef,
/// mirroring `GospGeography` for groups of stop places.
struct StopGeography {
    locality: Option<String>,
    locality_gid: Option<String>,
    county: Option<String>,
    county_gid: Option<String>,
}

fn resolve_stop_geography(
    sp: &StopPlaceXml,
    topo_places: &HashMap<String, TopographicPlaceXml>,
) -> StopGeography {
    let locality_gid = sp.topographic_place_ref.as_ref().map(|r| r.ref_.clone());
    let locality = locality_gid.as_ref().and_then(|gid| {
        topo_places.get(gid).and_then(|tp| tp.descriptor.as_ref()?.name.clone())
    });
    let county_gid = locality_gid.as_ref().and_then(|gid| {
        topo_places.get(gid).and_then(|tp| tp.parent_ref.as_ref().map(|r| r.ref_.clone()))
    });
    let county = county_gid.as_ref().and_then(|gid| {
        topo_places.get(gid).and_then(|tp| tp.descriptor.as_ref()?.name.clone())
    });
    StopGeography { locality, locality_gid, county, county_gid }
}

/// Categories for a stop place: `visible` feeds the human-facing `tags` extra field;
/// `indexed` (a superset of `visible`) feeds Photon's category filters.
struct StopCategories {
    visible: Vec<String>,
    indexed: Vec<String>,
}

fn build_stop_categories(
    sp: &StopPlaceXml,
    role: &StopPlaceRole,
    inferred_types: &[String],
    country: &Country,
    geography: &StopGeography,
    fare_zones: &StopFareZones,
) -> StopCategories {
    let source_cat = match role {
        StopPlaceRole::Parent => LEGACY_SOURCE_OPENSTREETMAP,
        StopPlaceRole::Child => LEGACY_SOURCE_GEONAMES,
        StopPlaceRole::Standalone => LEGACY_SOURCE_WHOSONFIRST,
    };
    let multimodal_cat = match role {
        StopPlaceRole::Parent => Some("multimodal.parent".to_string()),
        StopPlaceRole::Child => Some("multimodal.child".to_string()),
        StopPlaceRole::Standalone => None,
    };

    let mut visible_cats = vec![
        LEGACY_LAYER_VENUE.to_string(),
    ];
    if sp.transport_mode.as_deref() == Some("funicular") {
        visible_cats.push(format!("{LEGACY_CATEGORY_PREFIX}funicular"));
    }
    visible_cats.push(source_cat.to_string());

    let mut indexed_cats = visible_cats.clone();
    for t in inferred_types {
        indexed_cats.push(format!("{LEGACY_CATEGORY_PREFIX}{t}"));
        // First-class facet for v3's stopPlaceTypes filter; legacy.category.* stays for v2.
        indexed_cats.push(format!("{STOP_PLACE_TYPE_PREFIX}{t}"));
    }
    let register = register(&sp.id);
    indexed_cats.push(format!("{SOURCE_STOP_PLACE_PREFIX}{register}.{}", role.as_str()));
    indexed_cats.push(format!("{SOURCE_STOP_PLACE_PREFIX}{register}"));
    indexed_cats.push(LAYER_STOP_PLACE.to_string());
    append_zone_categories(&mut indexed_cats, sp, fare_zones);
    indexed_cats.push(format!("{COUNTRY_PREFIX}{}", country.alpha2));
    if let Some(gid) = &geography.county_gid { indexed_cats.push(county_ids_category(gid)); }
    if let Some(gid) = &geography.locality_gid { indexed_cats.push(locality_ids_category(gid)); }
    if let Some(mc) = multimodal_cat { indexed_cats.push(mc); }
    indexed_cats.push(as_category(&sp.id));

    StopCategories { visible: visible_cats, indexed: indexed_cats }
}

/// Append zone categories in 4 passes:
/// 1. Tariff zone IDs from the stop's zone refs (`tariff_zone_id.RUT.TariffZone.1`)
/// 2. Fare zone IDs from the stop's and its children's zone refs (`fare_zone_id.RUT.FareZone.4`)
/// 3. Tariff zone authorities from the ref prefixes (`tariff_zone_authority.RUT`)
/// 4. Fare zone authorities from the input's `<FareFrame>` (`fare_zone_authority.RUT.Authority.RUT`)
fn append_zone_categories(
    indexed_cats: &mut Vec<String>,
    sp: &StopPlaceXml,
    fare_zones: &StopFareZones,
) {
    for ref_ in tariff_zone_refs(sp) {
        indexed_cats.push(tariff_zone_id_category(ref_));
    }
    for id in &fare_zones.ids {
        indexed_cats.push(fare_zone_id_category(id));
    }
    // Zone refs follow the pattern "AUTHORITY:TariffZone:NUMBER", so the authority
    // is the prefix before the first colon.
    let mut seen_tz_auth = HashSet::new();
    for ref_ in tariff_zone_refs(sp) {
        if let Some(auth) = ref_.split(':').next() {
            let cat = format!("{TARIFF_ZONE_AUTH_PREFIX}{auth}");
            if seen_tz_auth.insert(cat.clone()) {
                indexed_cats.push(cat);
            }
        }
    }
    let mut seen_fz_auth = HashSet::new();
    for auth_ref in &fare_zones.authorities {
        let cat = fare_zone_authority_category(auth_ref);
        if seen_fz_auth.insert(cat.clone()) {
            indexed_cats.push(cat);
        }
    }
}

/// The stop's `:TariffZone:`-shaped refs. `:FareZone:` refs share the element but are not tariff zones.
fn tariff_zone_refs(sp: &StopPlaceXml) -> impl Iterator<Item = &str> {
    zone_refs(sp).filter(|ref_| !ref_.contains(":FareZone:"))
}

fn fare_zone_refs(sp: &StopPlaceXml) -> impl Iterator<Item = &str> {
    zone_refs(sp).filter(|ref_| ref_.contains(":FareZone:"))
}

fn zone_refs(sp: &StopPlaceXml) -> impl Iterator<Item = &str> {
    sp.tariff_zones.iter()
        .flat_map(|tz| tz.refs.iter())
        .filter_map(ZoneRefXml::ref_)
}

/// One stop's fare zones. Authority refs look like `RUT:Authority:RUT`; they can't be derived
/// from the zone prefix (`FIN:FareZone:31` -> `FIN:Authority:FIN_ID`), so they come from the
/// input's `<FareFrame>`.
struct StopFareZones {
    ids: Vec<String>,
    authorities: Vec<String>,
}

impl StopFareZones {
    /// A zone shared by a parent and its children, or listed twice, must not duplicate a category.
    fn sort_dedup(&mut self) {
        for v in [&mut self.ids, &mut self.authorities] {
            v.sort();
            v.dedup();
        }
    }
}

/// Indexed alt names: the stop's own alternative names plus, for a multimodal parent, each
/// child's name and alternative names. Without the children's aliases a parent misses queries
/// its children match (e.g. "Nasjonalteatret"), and the proxy's default `multimodal=parent`
/// then filters away the only hits. Names carried from dropped duplicates follow the same path.
fn build_stop_alt_names(
    sp: &StopPlaceXml,
    sp_name: &str,
    child_stops: &[&StopPlaceXml],
    carried: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    let carried_for = |id: &str| carried.get(id).into_iter().flatten().filter(|n| n.as_str() != sp_name).cloned();
    let mut alt_names: Vec<String> = alt_stop_names(sp, sp_name, None);
    alt_names.extend(carried_for(&sp.id));
    for cs in child_stops {
        alt_names.extend(cs.name.clone());
        alt_names.extend(alt_stop_names(cs, sp_name, None));
        alt_names.extend(carried_for(&cs.id));
    }
    dedup_preserve_order(&mut alt_names);
    alt_names
}

#[allow(clippy::too_many_arguments)]
fn build_stop_extra(
    sp: &StopPlaceXml,
    role: &StopPlaceRole,
    country: &Country,
    geography: &StopGeography,
    visible_alt: &[String],
    visible_cats: &[String],
    inferred_types: &[String],
    child_stops: &[&StopPlaceXml],
    fare_zones: &StopFareZones,
) -> Extra {
    let stop_place_role = role.as_str();
    let tariff_refs: Vec<String> = tariff_zone_refs(sp).map(String::from).collect();
    let (tariff_zone_list, fare_zone_list) = (join_osm_values(&tariff_refs), join_osm_values(&fare_zones.ids));

    let description = sp.description.as_ref()
        .filter(|d| !d.is_empty())
        .map(|d| {
            let eng = translator::translate(d);
            format!("nor:{d};eng:{eng}")
        });

    let transport_mode = collect_transport_modes(sp, child_stops);

    let stop_place_type_str = if inferred_types.is_empty() {
        None
    } else {
        Some(inferred_types.join(OSM_TAG_SEPARATOR))
    };

    Extra {
        id: Some(sp.id.clone()),
        source: Some(register(&sp.id)),
        accuracy: Some("point".to_string()),
        country_a: Some(country.alpha3.clone()),
        county_gid: geography.county_gid.clone(),
        locality: geography.locality.clone(),
        locality_gid: geography.locality_gid.clone(),
        tariff_zones: tariff_zone_list,
        fare_zones: fare_zone_list,
        alt_name: join_osm_values(visible_alt),
        description,
        tags: join_osm_values(visible_cats),
        transport_mode,
        stop_place_type: stop_place_type_str,
        stop_place_role: Some(stop_place_role.to_string()),
        ..Default::default()
    }
}

/// A non-secondary GoSP's importance, capped at `GOSP_IMPORTANCE_CAP` so the group doesn't
/// swallow an exact member-name match.
fn gosp_importance(
    importance_calc: &ImportanceCalculator,
    gosp: &GroupOfStopPlacesXml,
    stop_popularities: &HashMap<String, i64>,
) -> f64 {
    let capped = capped_gosp_importance(importance_calc, gosp, stop_popularities);
    let country = gosp.centroid.as_ref()
        .and_then(|c| geo::get_country(&Coordinate::new(c.location.latitude, c.location.longitude)))
        .unwrap_or_else(Country::no);
    importance_calc.apply_country_factor(capped, Some(&country))
}

fn capped_gosp_importance(
    importance_calc: &ImportanceCalculator,
    gosp: &GroupOfStopPlacesXml,
    stop_popularities: &HashMap<String, i64>,
) -> f64 {
    let pop = calculate_gosp_popularity(gosp, stop_popularities);
    importance_calc.calculate_importance_for(&gosp.id, pop).min(GOSP_IMPORTANCE_CAP)
}

/// Member stop id -> the most its hub importance may be lifted to, before the country factor so a
/// foreign group's lower importance doesn't squash its hubs together.
fn hub_caps<'a>(
    importance_calc: &ImportanceCalculator,
    groups: &[(&'a GroupOfStopPlacesXml, f64)],
    secondaries: &HashMap<&str, &GroupOfStopPlacesXml>,
    stop_popularities: &HashMap<String, i64>,
) -> HashMap<&'a str, f64> {
    groups.iter()
        .filter(|(gosp, _)| is_convertible(gosp) && !secondaries.contains_key(gosp.id.as_str()))
        .flat_map(|(gosp, _)| {
            let cap = capped_gosp_importance(importance_calc, gosp, stop_popularities) - HUB_BOOST;
            gosp_members(gosp).iter().map(move |m| (m.ref_.as_str(), cap))
        })
        .collect()
}

fn is_hub(sp: &StopPlaceXml, children: &[&StopPlaceXml]) -> bool {
    std::iter::once(sp).chain(children.iter().copied())
        .filter_map(|s| s.stop_place_type.as_deref())
        .any(|t| HUB_STOP_TYPES.contains(&t))
}

/// `convert_gosp` drops groups without a name or centroid.
fn is_convertible(gosp: &GroupOfStopPlacesXml) -> bool {
    gosp.name.is_some() && gosp.centroid.is_some()
}

pub(crate) fn convert_gosp(
    stop_place: &StopPlaceConfig,
    importance_calc: &ImportanceCalculator,
    gosp: &GroupOfStopPlacesXml,
    topo_places: &HashMap<String, TopographicPlaceXml>,
    stop_popularities: &HashMap<String, i64>,
    stop_by_id: &HashMap<&str, &StopPlaceXml>,
    is_secondary: bool,
) -> Option<NominatimPlace> {
    let centroid_xml = gosp.centroid.as_ref()?;
    let coord = Coordinate::new(centroid_xml.location.latitude, centroid_xml.location.longitude);
    let group_name = gosp.name.as_deref()?;

    let GospGeography { locality, locality_gid, county, county_gid } =
        resolve_gosp_geography(gosp, topo_places, stop_by_id);

    let country = geo::get_country(&coord).unwrap_or_else(Country::no);
    // Secondary GoSPs ride the floor (never below) so they sink under real stops.
    let raw_importance = if is_secondary {
        SECONDARY_GOSP_IMPORTANCE.max(IMPORTANCE_FLOOR)
    } else {
        gosp_importance(importance_calc, gosp, stop_popularities)
    };
    let importance = RawNumber::from_f64_6dp(raw_importance);

    let visible_cats = vec![
        LAYER_GOSP.to_string(),
        LEGACY_LAYER_ADDRESS.to_string(),
        LEGACY_SOURCE_WHOSONFIRST.to_string(),
        format!("{LEGACY_CATEGORY_PREFIX}{GOSP}"),
    ];
    let mut indexed_cats = visible_cats.clone();
    indexed_cats.push(format!("{SOURCE_STOP_PLACE_PREFIX}{}", register(&gosp.id)));
    indexed_cats.push(format!("{COUNTRY_PREFIX}{}", country.alpha2));
    if let Some(gid) = &county_gid { indexed_cats.push(county_ids_category(gid)); }
    if let Some(gid) = &locality_gid { indexed_cats.push(locality_ids_category(gid)); }
    indexed_cats.push(as_category(&gosp.id));

    // Secondary GoSPs use rank_address 0 so Photon maps them to AddressType.OTHER instead of
    // HOUSE. In the autocomplete short-query path (`SearchQueryBuilder.setupShortQuery`), every
    // doc whose `OBJECT_TYPE != "other"` earns a +0.4 function-score weight; secondary GoSPs
    // forfeit that boost. With the importance floor, that sinks a secondary group below real stops
    // without modifying any user-visible field.
    let rank_address = if is_secondary { 0 } else { stop_place.group_of_stop_places.rank_address };

    // Only member names, not their alternative names: a group's importance beats any member's,
    // so an inherited alias makes the group outrank the stop that actually carries it. They go in
    // context (`other1`, `other2`, ...) rather than alt_name because `SearchQueryBuilder`'s
    // short-query path searches `collector.name`, where a word many members share
    // ("bussterminal", "stasjon") filled the results with groups. Every Norwegian group is named
    // after its locality and its members carry that name, so "oslo s" still reaches the group
    // through its own name, with the member names in context adding score.
    let mut member_names: Vec<String> = gosp.members.as_ref()
        .map(|m| m.refs.iter()
            .filter_map(|r| stop_by_id.get(r.ref_.as_str()).copied())
            .filter_map(|sp| sp.name.clone())
            .filter(|n| n != group_name)
            .collect())
        .unwrap_or_default();
    dedup_preserve_order(&mut member_names);

    // Real extent over the member stops' coordinates (plus the group's own
    // centroid). Photon serves it as a per-feature `extent`; zero-area boxes
    // (no resolvable members) are skipped at index time.
    let mut min_lon = f64::INFINITY;
    let mut min_lat = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    for c in gosp.members.as_ref()
        .map(|m| m.refs.as_slice()).unwrap_or_default().iter()
        .filter_map(|r| stop_by_id.get(r.ref_.as_str()).copied())
        .filter_map(|sp| sp.centroid.as_ref())
        .map(|c| Coordinate::new(c.location.latitude, c.location.longitude))
        .chain(std::iter::once(coord))
    {
        min_lon = min_lon.min(c.lon);
        min_lat = min_lat.min(c.lat);
        max_lon = max_lon.max(c.lon);
        max_lat = max_lat.max(c.lat);
    }
    let bbox = vec![min_lon, min_lat, max_lon, max_lat];

    Some(NominatimPlace {
        type_: "Place".to_string(),
        content: vec![PlaceContent {
            place_id: as_place_id(&gosp.id),
            object_type: "N".to_string(),
            object_id: 0,
            categories: indexed_cats,
            rank_address,
            importance,
            parent_place_id: Some(0),
            name: Some(Name {
                name: Some(group_name.to_string()),
                name_en: None,
                alt_name: None,
            }),
            address: Address {
                city: locality.clone(),
                county: county.clone(),
                other: other_address_keys(&member_names),
                ..Default::default()
            },
            housenumber: None,
            postcode: None,
            country_code: Some(country.alpha2.clone()),
            centroid: coord.centroid(),
            bbox,
            extra: Extra {
                id: Some(gosp.id.clone()),
                source: Some(register(&gosp.id)),
                accuracy: Some("point".to_string()),
                country_a: Some(country.alpha3),
                county_gid,
                locality,
                locality_gid,
                tags: join_osm_values(&visible_cats),
                ..Default::default()
            },
        }],
    })
}

struct GospGeography {
    locality: Option<String>,
    locality_gid: Option<String>,
    county: Option<String>,
    county_gid: Option<String>,
}

fn resolve_gosp_geography(
    gosp: &GroupOfStopPlacesXml,
    topo_places: &HashMap<String, TopographicPlaceXml>,
    stop_by_id: &HashMap<&str, &StopPlaceXml>,
) -> GospGeography {
    let group_name = gosp.name.as_deref().unwrap_or_default();
    let mut geo = GospGeography {
        locality: Some(group_name.to_string()),
        locality_gid: None,
        county: None,
        county_gid: None,
    };

    if let Some(members) = &gosp.members {
        for sp_ref in &members.refs {
            if let Some(sp) = stop_by_id.get(sp_ref.ref_.as_str()).copied()
                && let Some(topo_ref) = sp.topographic_place_ref.as_ref()
                && let Some(tp) = topo_places.get(&topo_ref.ref_)
                && tp.topographic_place_type.as_deref() == Some("municipality")
            {
                geo.locality_gid = Some(topo_ref.ref_.clone());
                geo.locality = tp.descriptor.as_ref().and_then(|d| d.name.clone());
                geo.county_gid = tp.parent_ref.as_ref().map(|r| r.ref_.clone());
                geo.county = geo.county_gid.as_ref().and_then(|gid| {
                    topo_places.get(gid).and_then(|tp2| tp2.descriptor.as_ref()?.name.clone())
                });
                break;
            }
        }
    }

    geo
}

/// GoSP popularity is the product of its members' popularities (empty product: 1.0,
/// the importance floor for GoSPs whose members couldn't be resolved). The caller
/// applies the group's own usage boost and the `GOSP_IMPORTANCE_CAP`.
fn calculate_gosp_popularity(
    gosp: &GroupOfStopPlacesXml,
    stop_popularities: &HashMap<String, i64>,
) -> f64 {
    let Some(members) = gosp.members.as_ref() else { return 1.0 };
    members.refs.iter()
        .filter_map(|r| stop_popularities.get(&r.ref_).copied())
        .fold(1.0, |acc, p| acc * p as f64)
}

fn determine_country(
    topo_places: &HashMap<String, TopographicPlaceXml>,
    sp: &StopPlaceXml,
    coord: &Coordinate,
) -> Country {
    if let Some(topo_ref) = sp.topographic_place_ref.as_ref()
        && let Some(tp) = topo_places.get(&topo_ref.ref_)
        && let Some(cr) = &tp.country_ref
        && let Some(c) = Country::parse(&cr.ref_)
    {
        return c;
    }
    geo::get_country(coord).unwrap_or_else(Country::no)
}

pub(crate) fn dedup_preserve_order(v: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    v.retain(|s| seen.insert(s.clone()));
}

/// `exclude_name` is the primary name of the document being built, which may be a parent or
/// group rather than `sp` itself.
pub(crate) fn alt_stop_names(
    sp: &StopPlaceXml,
    exclude_name: &str,
    name_type_filter: Option<&str>,
) -> Vec<String> {
    let Some(alt_names) = &sp.alternative_names else { return Vec::new() };
    alt_names.names.iter()
        .filter(|an| name_type_filter.is_none() || an.name_type.as_deref() == name_type_filter)
        .filter_map(|an| an.name.as_ref())
        .filter(|n| n.as_str() != exclude_name && !n.is_empty())
        .cloned()
        .collect()
}

pub(crate) fn format_transport_mode(sp: &StopPlaceXml) -> Option<String> {
    let mode = sp.transport_mode.as_ref()?;
    let submode = sp.bus_submode.as_ref()
        .or(sp.tram_submode.as_ref())
        .or(sp.rail_submode.as_ref())
        .or(sp.metro_submode.as_ref())
        .or(sp.air_submode.as_ref())
        .or(sp.water_submode.as_ref())
        .or(sp.telecabin_submode.as_ref());
    Some(match submode {
        Some(sub) => format!("{mode}:{sub}"),
        None => mode.clone(),
    })
}

pub(crate) fn collect_transport_modes(sp: &StopPlaceXml, child_stops: &[&StopPlaceXml]) -> Option<String> {
    let own = format_transport_mode(sp);
    let child_modes: Vec<String> = child_stops.iter().filter_map(|cs| format_transport_mode(cs)).collect();
    let mut all: Vec<String> = own.into_iter().chain(child_modes).collect();
    dedup_preserve_order(&mut all);
    if all.is_empty() { None } else { Some(all.join(OSM_TAG_SEPARATOR)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::helpers::*;
    use crate::common::importance::CountryFactors;

    static EMPTY_USAGE: std::sync::LazyLock<UsageBoost> =
        std::sync::LazyLock::new(UsageBoost::empty);

    static NO_AUTHORITIES: std::sync::LazyLock<HashMap<String, String>> =
        std::sync::LazyLock::new(HashMap::new);

    /// No `<FareFrame>` authorities: stops get whatever their own refs say.
    fn no_zones() -> &'static HashMap<String, String> {
        &NO_AUTHORITIES
    }

    fn stop_line<'a>(content: &'a str, stop_id: &str) -> &'a str {
        content.lines()
            .find(|l| l.contains(&format!("\"id\":\"{stop_id}\"")))
            .unwrap_or_else(|| panic!("no output line for {stop_id}"))
    }

    // ===== Transport mode formatting tests =====

    #[test]
    fn transport_mode_with_bus_submode() {
        let sp = make_stop_place_with_submode("1", "bus", Some("localBus"), None, None);
        assert_eq!(format_transport_mode(&sp), Some("bus:localBus".to_string()));
    }

    #[test]
    fn transport_mode_with_rail_submode() {
        let sp = make_stop_place_with_submode("1", "rail", None, Some("highSpeedRail"), None);
        assert_eq!(format_transport_mode(&sp), Some("rail:highSpeedRail".to_string()));
    }

    #[test]
    fn transport_mode_without_submode() {
        let sp = make_stop_place("1", "Test", Some("bus"), Some("onstreetBus"));
        assert_eq!(format_transport_mode(&sp), Some("bus".to_string()));
    }

    #[test]
    fn parent_collects_child_transport_modes() {
        let parent = make_stop_place("1", "Parent", Some("rail"), Some("railStation"));
        let child_bus = make_stop_place_with_submode("2", "bus", Some("localBus"), None, None);
        let child_tram = make_stop_place("3", "Tram", Some("tram"), None);
        let child_refs: Vec<&StopPlaceXml> = vec![&child_bus, &child_tram];
        let result = collect_transport_modes(&parent, &child_refs);
        assert_eq!(result, Some("rail;bus:localBus;tram".to_string()));
    }

    #[test]
    fn parent_preserves_duplicate_mode_keys_with_different_submodes() {
        let parent = make_stop_place_with_submode("1", "tram", None, None, Some("cityTram"));
        let child = make_stop_place("2", "Tram", Some("tram"), None);
        let child_refs: Vec<&StopPlaceXml> = vec![&child];
        let result = collect_transport_modes(&parent, &child_refs);
        assert_eq!(result, Some("tram:cityTram;tram".to_string()));
    }

    #[test]
    fn standalone_has_only_own_transport_mode() {
        let sp = make_stop_place_with_submode("1", "bus", Some("localBus"), None, None);
        let result = collect_transport_modes(&sp, &[]);
        assert_eq!(result, Some("bus:localBus".to_string()));
    }

    // ===== Alternative names tests =====

    #[test]
    fn only_label_visible_in_extra_alt_name() {
        let sp = make_stop_place_with_alt_names("1", "Oslo S", vec![
            ("Oslo Sentralstasjon", Some("label")),
            ("Oslo Central Station", Some("translation")),
            ("Jernbanetorget", None),
        ]);
        let visible = alt_stop_names(&sp, "Oslo S", Some("label"));
        let indexed = alt_stop_names(&sp, "Oslo S", None);
        assert!(visible.contains(&"Oslo Sentralstasjon".to_string()));
        assert!(!visible.contains(&"Oslo Central Station".to_string()));
        assert!(!visible.contains(&"Jernbanetorget".to_string()));
        assert!(indexed.contains(&"Oslo Sentralstasjon".to_string()));
        assert!(indexed.contains(&"Oslo Central Station".to_string()));
        assert!(indexed.contains(&"Jernbanetorget".to_string()));
    }

    #[test]
    fn alt_names_empty_when_none() {
        let sp = make_stop_place("1", "Simple Stop", None, None);
        let result = alt_stop_names(&sp, "Simple Stop", None);
        assert!(result.is_empty());
    }

    #[test]
    fn alt_names_exclude_primary_name() {
        let sp = make_stop_place_with_alt_names("1", "Oslo S", vec![
            ("Oslo S", Some("label")),
            ("Oslo Central", Some("translation")),
        ]);
        let result = alt_stop_names(&sp, "Oslo S", None);
        assert!(!result.contains(&"Oslo S".to_string()));
        assert!(result.contains(&"Oslo Central".to_string()));
    }

    #[test]
    fn parent_alt_name_inherits_child_names_and_aliases() {
        let config = test_config();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE);
        let parent = make_stop_place("NSR:StopPlace:58404", "Nationaltheatret", None, None);
        let child_rail = make_stop_place_with_alt_names("NSR:StopPlace:288", "Nationaltheatret stasjon", vec![
            ("Nationaltheatret", Some("alias")),        // equals the parent name: dropped
            ("Nasjonalteatret", Some("alias")),
            ("National Theatre", Some("translation")), // all name types are indexed, not just aliases
        ]);
        let child_tram = make_stop_place_with_alt_names("NSR:StopPlace:4081", "Nationaltheatret", vec![
            ("Nasjonalteatret", Some("alias")),
        ]);
        let result = convert_stop_place(
            config.stop_place.as_ref().unwrap(), &importance_calc, &parent, &HashMap::new(),
            no_zones(), 50, &[&child_rail, &child_tram], &SkipSet::default(), None,
        ).unwrap();
        // Trailing "Nationaltheatret" is the tram child's name: child names are only deduped,
        // not filtered against the parent's name.
        assert_eq!(
            result.content[0].name.as_ref().unwrap().alt_name.as_deref(),
            Some("Nationaltheatret stasjon;Nasjonalteatret;National Theatre;Nationaltheatret"),
        );
    }

    #[test]
    fn carried_names_reach_the_stop_and_its_parent() {
        let config = test_config();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE);
        let parent = make_stop_place("SSR:StopPlace:1", "Gällö", None, None);
        let mut child = make_stop_place("SSR:StopPlace:2", "Gällö järnvägsstation", Some("rail"), Some("railStation"));
        child.parent_site_ref = Some(RefAttr { ref_: "SSR:StopPlace:1".to_string() });
        let skip = SkipSet {
            carried_names: HashMap::from([
                ("SSR:StopPlace:1".to_string(), vec!["Gällö".to_string(), "Gjellø".to_string()]),
                ("SSR:StopPlace:2".to_string(), vec!["Gällö station".to_string()]),
            ]),
            ..SkipSet::default()
        };
        let alt_name = |sp: &StopPlaceXml, children: &[&StopPlaceXml]| {
            let place = convert_stop_place(
                config.stop_place.as_ref().unwrap(), &importance_calc, sp, &HashMap::new(),
                no_zones(), 50, children, &skip, None,
            ).unwrap();
            place.content[0].name.as_ref().unwrap().alt_name.clone()
        };
        assert_eq!(alt_name(&parent, &[&child]).as_deref(), Some("Gjellø;Gällö järnvägsstation;Gällö station"));
        assert_eq!(alt_name(&child, &[]).as_deref(), Some("Gällö station"));
    }

    // ===== Category tests =====

    #[test]
    fn swedish_stop_is_sourced_from_ssr() {
        let config = test_config();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE);
        let sp = make_stop_place("SSR:StopPlace:1", "Test", Some("rail"), Some("railStation"));
        let result = convert_stop_place(
            config.stop_place.as_ref().unwrap(), &importance_calc, &sp, &HashMap::new(),
            no_zones(), 50, &[], &SkipSet::default(), None,
        ).unwrap();
        let content = &result.content[0];
        assert_eq!(content.extra.source.as_deref(), Some("ssr"));
        assert!(content.categories.iter().any(|c| c == "source.ssr"));
        assert!(!content.categories.iter().any(|c| c.starts_with("source.nsr")));
    }

    #[test]
    fn funicular_transport_mode_included_in_categories() {
        let config = test_config();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE);
        let sp = make_stop_place("NSR:StopPlace:1", "Test", Some("funicular"), Some("other"));
        let result = convert_stop_place(
            config.stop_place.as_ref().unwrap(), &importance_calc, &sp, &HashMap::new(),
            no_zones(), 50, &[], &SkipSet::default(), None,
        ).unwrap();
        let cats = &result.content[0].categories;
        assert!(cats.iter().any(|c| c == "legacy.category.funicular"));
        assert!(cats.iter().any(|c| c == "legacy.category.other"));
    }

    #[test]
    fn bus_transport_mode_not_in_categories() {
        let config = test_config();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE);
        let sp = make_stop_place("NSR:StopPlace:1", "Test", Some("bus"), Some("onstreetBus"));
        let result = convert_stop_place(
            config.stop_place.as_ref().unwrap(), &importance_calc, &sp, &HashMap::new(),
            no_zones(), 50, &[], &SkipSet::default(), None,
        ).unwrap();
        let cats = &result.content[0].categories;
        assert!(!cats.iter().any(|c| c == "legacy.category.bus"));
        assert!(cats.iter().any(|c| c == "legacy.category.onstreetBus"));
    }

    #[test]
    fn stop_place_types_indexed_as_first_class_facet() {
        let config = test_config();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE);
        let sp = make_stop_place("NSR:StopPlace:1", "Test", Some("rail"), Some("railStation"));
        let result = convert_stop_place(
            config.stop_place.as_ref().unwrap(), &importance_calc, &sp, &HashMap::new(),
            no_zones(), 50, &[], &SkipSet::default(), None,
        ).unwrap();
        let cats = &result.content[0].categories;
        assert!(cats.iter().any(|c| c == "stop_place_type.railStation"), "{cats:?}");
    }

    #[test]
    fn parent_stop_includes_child_types_and_multimodal_category() {
        let config = test_config();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE);
        let sp = make_stop_place("NSR:StopPlace:Parent", "Hub", Some("funicular"), Some("other"));
        let bus = make_stop_place("NSR:StopPlace:C1", "Bus", None, Some("onstreetBus"));
        let rail = make_stop_place("NSR:StopPlace:C2", "Rail", None, Some("railStation"));
        let metro = make_stop_place("NSR:StopPlace:C3", "Metro", None, Some("metroStation"));
        let result = convert_stop_place(
            config.stop_place.as_ref().unwrap(), &importance_calc, &sp, &HashMap::new(),
            no_zones(), 50, &[&bus, &rail, &metro], &SkipSet::default(), None,
        ).unwrap();
        let cats = &result.content[0].categories;
        assert!(cats.iter().any(|c| c == "legacy.category.funicular"));
        assert!(cats.iter().any(|c| c == "legacy.category.onstreetBus"));
        assert!(cats.iter().any(|c| c == "legacy.category.railStation"));
        assert!(cats.iter().any(|c| c == "legacy.category.metroStation"));
        // Child types also land in the v3 facet, so a multimodal parent hub
        // matches stopPlaceTypes filters for its children's types.
        assert!(cats.iter().any(|c| c == "stop_place_type.railStation"));
        assert!(cats.iter().any(|c| c == "stop_place_type.metroStation"));
        assert!(cats.iter().any(|c| c == "multimodal.parent"));
        // First-class per-feature role surfaced to the v3 proxy via extra.
        assert_eq!(result.content[0].extra.stop_place_role.as_deref(), Some("parent"));
    }

    #[test]
    fn extra_stop_place_role_matches_classification() {
        let config = test_config();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE);

        // Standalone: no children, no parent ref.
        let standalone = make_stop_place("NSR:StopPlace:Solo", "Solo", Some("bus"), Some("onstreetBus"));
        let res = convert_stop_place(
            config.stop_place.as_ref().unwrap(), &importance_calc, &standalone, &HashMap::new(),
            no_zones(), 50, &[], &SkipSet::default(), None,
        ).unwrap();
        assert_eq!(res.content[0].extra.stop_place_role.as_deref(), Some("standalone"));

        // Child: carries a ParentSiteRef.
        let mut child = make_stop_place("NSR:StopPlace:Kid", "Kid", Some("bus"), Some("onstreetBus"));
        child.parent_site_ref = Some(RefAttr { ref_: "NSR:StopPlace:Parent".to_string() });
        let res = convert_stop_place(
            config.stop_place.as_ref().unwrap(), &importance_calc, &child, &HashMap::new(),
            no_zones(), 50, &[], &SkipSet::default(), None,
        ).unwrap();
        assert_eq!(res.content[0].extra.stop_place_role.as_deref(), Some("child"));

        // Children win over a parent ref (not expected in NSR, but pinned).
        let mut both = make_stop_place("NSR:StopPlace:Both", "Both", Some("bus"), Some("onstreetBus"));
        both.parent_site_ref = Some(RefAttr { ref_: "NSR:StopPlace:Grandparent".to_string() });
        let bus_child = make_stop_place("NSR:StopPlace:C1", "Bus", None, Some("onstreetBus"));
        let res = convert_stop_place(
            config.stop_place.as_ref().unwrap(), &importance_calc, &both, &HashMap::new(),
            no_zones(), 50, &[&bus_child], &SkipSet::default(), None,
        ).unwrap();
        assert_eq!(res.content[0].extra.stop_place_role.as_deref(), Some("parent"));
    }

    #[test]
    fn convertible_points_carry_children_modes_and_names() {
        let parent = make_stop_place("NSR:StopPlace:60331", "Göteborg flygplats", None, None);
        let mut air = make_stop_place("NSR:StopPlace:60330", "Göteborg flygplats", Some("air"), Some("airport"));
        let mut bus = make_stop_place("NSR:StopPlace:60169", "Landvetter flygplats", Some("bus"), Some("onstreetBus"));
        for c in [&mut air, &mut bus] {
            c.parent_site_ref = Some(RefAttr { ref_: "NSR:StopPlace:60331".to_string() });
        }
        let result = ParseResult {
            stop_places: vec![parent, air, bus],
            groups: vec![],
            topo_places: HashMap::new(),
            fare_zone_authorities: HashMap::new(),
        };
        let config = test_config();
        let points = convertible_points(&result, config.stop_place.as_ref().unwrap(), &UsageBoost::empty());
        assert_eq!(points[0].names, ["Göteborg flygplats"]);
        assert_eq!(points[0].indexed, ["gøteborg flygplats", "landvetter flygplats"]);
        assert_eq!(points[2].parent.as_deref(), Some("NSR:StopPlace:60331"));
        let modes: Vec<Vec<String>> = points.into_iter().map(|p| p.modes).collect();
        assert_eq!(modes, [vec!["air", "bus"], vec!["air"], vec!["bus"]]);
    }

    // ===== Full conversion tests =====

    #[test]
    fn convert_stop_places_xml_produces_output() {
        let config = test_config();
        let input = test_data_path("stopPlaces.xml");
        let output = std::env::temp_dir().join("test_stopplace_convert_output.ndjson");
        convert_all(&config, &input, &output, false, &UsageBoost::empty(), &SkipSet::default()).unwrap();
        let content = std::fs::read_to_string(&output).unwrap();
        assert!(content.contains("NominatimDumpFile"));
        assert!(content.contains("NSR:StopPlace:56697"));
        let _ = std::fs::remove_file(&output);
    }

    #[test]
    fn convert_leaves_out_skipped_stops() {
        let config = test_config();
        let input = test_data_path("stopPlaces.xml");
        let output = std::env::temp_dir().join("test_stopplace_skip_output.ndjson");
        let skip = skip_ids(&[
            "NSR:StopPlace:56697",
            // parent of 305 and 59649
            "NSR:StopPlace:59650",
            // all members of NSR:GroupOfStopPlaces:72
            "NSR:StopPlace:56851", "NSR:StopPlace:56689", "NSR:StopPlace:56676", "NSR:StopPlace:59048",
        ]);
        convert_all(&config, &input, &output, false, &UsageBoost::empty(), &skip).unwrap();
        let content = std::fs::read_to_string(&output).unwrap();
        assert!(!content.contains("\"id\":\"NSR:StopPlace:56697\""));
        assert!(!content.contains("\"id\":\"NSR:StopPlace:59650\""));
        assert!(!content.contains("\"id\":\"NSR:GroupOfStopPlaces:72\""));
        assert!(content.contains("\"id\":\"NSR:GroupOfStopPlaces:1\""));
        let orphan = stop_line(&content, "NSR:StopPlace:305");
        assert!(!orphan.contains("multimodal.child"), "{orphan}");
        let _ = std::fs::remove_file(&output);
    }

    fn skip_ids(ids: &[&str]) -> SkipSet {
        SkipSet { ids: ids.iter().map(|id| id.to_string()).collect(), ..SkipSet::default() }
    }

    #[test]
    fn group_of_skipped_stops_stays_when_one_was_replaced() {
        let output = std::env::temp_dir().join("test_stopplace_replaced_group.ndjson");
        let mut skip = skip_ids(&["NSR:StopPlace:56851", "NSR:StopPlace:56689", "NSR:StopPlace:56676", "NSR:StopPlace:59048"]);
        skip.replaced.insert("NSR:StopPlace:56689".to_string());
        convert_all(&test_config(), &test_data_path("stopPlaces.xml"), &output, false, &UsageBoost::empty(), &skip).unwrap();
        let content = std::fs::read_to_string(&output).unwrap();
        let _ = std::fs::remove_file(&output);
        assert!(content.contains("\"id\":\"NSR:GroupOfStopPlaces:72\""));
        assert!(!content.contains("\"id\":\"NSR:StopPlace:56689\""));
    }

    #[test]
    fn carried_factors_raise_popularity_but_never_lower_it() {
        use super::super::registers::Factors;
        let importance = |factors: Factors| {
            let output = std::env::temp_dir().join(format!("test_carried_factors_{}.ndjson", factors.interchange));
            let skip = SkipSet {
                carried_factors: HashMap::from([("NSR:StopPlace:56697".to_string(), factors)]),
                ..SkipSet::default()
            };
            convert_all(&test_config(), &test_data_path("stopPlaces.xml"), &output, false, &UsageBoost::empty(), &skip).unwrap();
            let content = std::fs::read_to_string(&output).unwrap();
            let _ = std::fs::remove_file(&output);
            let line: serde_json::Value = serde_json::from_str(stop_line(&content, "NSR:StopPlace:56697")).unwrap();
            line["content"][0]["importance"].as_f64().unwrap()
        };
        let own = importance(Factors { interchange: 0.01, usage: 0.01 });
        assert!(importance(Factors { interchange: 10.0, usage: 2.0 }) > own);
        assert_eq!(own, importance(Factors { interchange: 1.0, usage: 1.0 }));
    }

    #[test]
    fn skipped_parent_keeps_feeding_its_group() {
        let stop = |id: &str, kind: &str, parent: &str| format!(
            r#"<StopPlace id="{id}"><Name>{id}</Name><Centroid><Location><Longitude>10.7</Longitude>
            <Latitude>59.9</Latitude></Location></Centroid><StopPlaceType>{kind}</StopPlaceType>{parent}</StopPlace>"#);
        let xml = [
            stop("NSR:StopPlace:1", "", ""),
            stop("NSR:StopPlace:2", "railStation", r#"<ParentSiteRef ref="NSR:StopPlace:1"/>"#),
            stop("NSR:StopPlace:3", "onstreetBus", ""),
            r#"<GroupOfStopPlaces id="NSR:GroupOfStopPlaces:1"><Name>G</Name><Centroid><Location>
            <Longitude>10.7</Longitude><Latitude>59.9</Latitude></Location></Centroid><members>
            <StopPlaceRef ref="NSR:StopPlace:1"/><StopPlaceRef ref="NSR:StopPlace:3"/></members></GroupOfStopPlaces>"#.into(),
        ].concat();
        let input = std::env::temp_dir().join("test_skipped_parent.xml");
        std::fs::write(&input, format!("<root>{xml}</root>")).unwrap();
        let group_line = |skip: &[&str]| {
            let output = std::env::temp_dir().join("test_skipped_parent.ndjson");
            let skip = skip_ids(skip);
            convert_all(&test_config(), &input, &output, false, &UsageBoost::empty(), &skip).unwrap();
            let content = std::fs::read_to_string(&output).unwrap();
            let _ = std::fs::remove_file(&output);
            (stop_line(&content, "NSR:GroupOfStopPlaces:1").to_string(), content)
        };
        let (unskipped, _) = group_line(&[]);
        let (skipped, content) = group_line(&["NSR:StopPlace:1"]);
        assert_eq!(skipped, unskipped);
        assert!(!stop_line(&content, "NSR:StopPlace:2").contains("multimodal.child"));
        let _ = std::fs::remove_file(&input);
    }

    #[test]
    fn convert_produces_group_of_stop_places() {
        let config = test_config();
        let input = test_data_path("stopPlaces.xml");
        let output = std::env::temp_dir().join("test_gosp_convert_output.ndjson");
        convert_all(&config, &input, &output, false, &UsageBoost::empty(), &SkipSet::default()).unwrap();
        let content = std::fs::read_to_string(&output).unwrap();
        assert!(content.contains("NSR:GroupOfStopPlaces:1"));
        assert!(content.contains("NSR:GroupOfStopPlaces:72"));
        assert!(content.contains("\"name\":\"Oslo\""));
        assert!(content.contains(LAYER_GOSP));

        // stop_place_role is stop-place-only: GOSP lines must omit it, stop lines must carry it.
        // Keyed on the layer tag so GOSP member refs mentioning stop ids don't false-match.
        for line in content.lines().filter(|l| l.contains(LAYER_GOSP)) {
            assert!(!line.contains("\"stop_place_role\""), "GOSP must not carry stop_place_role: {line}");
        }
        assert!(
            content.lines().any(|l| l.contains("\"stop_place_role\"")),
            "expected at least one stop place to carry stop_place_role",
        );

        let _ = std::fs::remove_file(&output);
    }

    #[test]
    fn gosp_context_contains_member_stop_names_not_id() {
        let config = test_config();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE);

        let oslo_s = make_stop_place("NSR:StopPlace:59872", "Oslo S", Some("rail"), Some("railStation"));
        let oslo_bus = make_stop_place("NSR:StopPlace:58366", "Oslo Bussterminal", Some("bus"), Some("busStation"));
        let stop_by_id: HashMap<&str, &StopPlaceXml> = HashMap::from([
            ("NSR:StopPlace:59872", &oslo_s),
            ("NSR:StopPlace:58366", &oslo_bus),
        ]);

        let gosp = GroupOfStopPlacesXml {
            id: "NSR:GroupOfStopPlaces:1".to_string(),
            name: Some("Oslo".to_string()),
            centroid: Some(CentroidXml { location: LocationXml { longitude: 10.75, latitude: 59.91 } }),
            members: Some(MembersXml {
                refs: vec![
                    RefAttr { ref_: "NSR:StopPlace:59872".to_string() },
                    RefAttr { ref_: "NSR:StopPlace:58366".to_string() },
                ],
            }),
        };

        let result = convert_gosp(
            config.stop_place.as_ref().unwrap(), &importance_calc, &gosp, &HashMap::new(),
            &HashMap::new(), &stop_by_id, false,
        ).unwrap();

        let other = &result.content[0].address.other;
        let members: Vec<&str> = other.values().map(String::as_str).collect();
        assert_eq!(members, vec!["Oslo S", "Oslo Bussterminal"]);
        assert_eq!(other.keys().collect::<Vec<_>>(), vec!["other1", "other2"]);
        assert_eq!(result.content[0].name.as_ref().unwrap().alt_name, None);
    }

    #[test]
    fn gosp_context_excludes_member_alt_names() {
        // Deliberate: inheriting "Oslo Sentralstasjon" would make the 0.92-importance group
        // outrank Oslo S itself on that query. Unlike a multimodal parent's children, members
        // are never hidden by the proxy's multimodal=parent filter, so there is nothing to fix.
        let config = test_config();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE);

        let oslo_s = make_stop_place_with_alt_names("NSR:StopPlace:59872", "Oslo S", vec![
            ("Oslo Sentralstasjon", Some("alias")),
        ]);
        let stop_by_id: HashMap<&str, &StopPlaceXml> =
            HashMap::from([("NSR:StopPlace:59872", &oslo_s)]);

        let gosp = GroupOfStopPlacesXml {
            id: "NSR:GroupOfStopPlaces:1".to_string(),
            name: Some("Oslo".to_string()),
            centroid: Some(CentroidXml { location: LocationXml { longitude: 10.75, latitude: 59.91 } }),
            members: Some(MembersXml {
                refs: vec![RefAttr { ref_: "NSR:StopPlace:59872".to_string() }],
            }),
        };

        let result = convert_gosp(
            config.stop_place.as_ref().unwrap(), &importance_calc, &gosp, &HashMap::new(),
            &HashMap::new(), &stop_by_id, false,
        ).unwrap();

        let members: Vec<&str> =
            result.content[0].address.other.values().map(String::as_str).collect();
        assert_eq!(members, vec!["Oslo S"], "member alt names must not be inherited");
    }

    #[test]
    fn gosp_bbox_spans_member_stops() {
        let config = test_config();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE);

        let mut west = make_stop_place("NSR:StopPlace:1", "West", Some("bus"), None);
        west.centroid = Some(CentroidXml { location: LocationXml { longitude: 10.70, latitude: 59.90 } });
        let mut east = make_stop_place("NSR:StopPlace:2", "East", Some("bus"), None);
        east.centroid = Some(CentroidXml { location: LocationXml { longitude: 10.80, latitude: 59.95 } });
        let stop_by_id: HashMap<&str, &StopPlaceXml> = HashMap::from([
            ("NSR:StopPlace:1", &west),
            ("NSR:StopPlace:2", &east),
        ]);

        let gosp = GroupOfStopPlacesXml {
            id: "NSR:GroupOfStopPlaces:9".to_string(),
            name: Some("Testby".to_string()),
            centroid: Some(CentroidXml { location: LocationXml { longitude: 10.75, latitude: 59.92 } }),
            members: Some(MembersXml {
                refs: vec![
                    RefAttr { ref_: "NSR:StopPlace:1".to_string() },
                    RefAttr { ref_: "NSR:StopPlace:2".to_string() },
                ],
            }),
        };

        let result = convert_gosp(
            config.stop_place.as_ref().unwrap(), &importance_calc, &gosp, &HashMap::new(),
            &HashMap::new(), &stop_by_id, false,
        ).unwrap();

        let bbox = &result.content[0].bbox;
        assert_eq!(bbox, &vec![10.70, 59.90, 10.80, 59.95], "bbox must span the member stops");
    }

    #[test]
    fn convert_caps_non_secondary_gosp_importance() {
        // A hub whose member popularities multiply past the importance ceiling must be pinned at
        // GOSP_IMPORTANCE_CAP, not 1.0, so an exact match on a member stop can still outrank it.
        let config = test_config();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE);

        let a = make_stop_place("NSR:StopPlace:337", "Oslo S", Some("rail"), Some("railStation"));
        let b = make_stop_place("NSR:StopPlace:58293", "Oslo Bussterminal", Some("bus"), Some("busStation"));
        let stop_by_id: HashMap<&str, &StopPlaceXml> =
            HashMap::from([("NSR:StopPlace:337", &a), ("NSR:StopPlace:58293", &b)]);
        let pops = HashMap::from([
            ("NSR:StopPlace:337".to_string(), 250_000_i64),
            ("NSR:StopPlace:58293".to_string(), 1_000_i64),
        ]); // product = 2.5e8 -> importance saturates well above the cap

        let gosp = GroupOfStopPlacesXml {
            id: "NSR:GroupOfStopPlaces:1".to_string(),
            name: Some("Oslo".to_string()),
            centroid: Some(CentroidXml { location: LocationXml { longitude: 10.75, latitude: 59.91 } }),
            members: Some(MembersXml {
                refs: vec![
                    RefAttr { ref_: "NSR:StopPlace:337".to_string() },
                    RefAttr { ref_: "NSR:StopPlace:58293".to_string() },
                ],
            }),
        };

        let result = convert_gosp(
            config.stop_place.as_ref().unwrap(), &importance_calc, &gosp, &HashMap::new(),
            &pops, &stop_by_id, false,
        ).unwrap();

        assert_eq!(result.content[0].importance.0, RawNumber::from_f64_6dp(GOSP_IMPORTANCE_CAP).0,
            "saturating non-secondary GoSP importance must be capped at GOSP_IMPORTANCE_CAP");
    }

    #[test]
    fn convert_gosp_applies_country_factor_after_cap() {
        // A saturating GoSP at a Stockholm centroid is capped, then scaled: 0.92 * 0.6 = 0.552.
        let sp: StopPlaceConfig = serde_json::from_str(
            r#"{ "input": { "file": "unused" }, "defaultValue": 50, "rankAddress": 30,
                 "stopTypeFactors": { "railStation": 2.0, "busStation": 2.0 },
                 "interchangeFactors": { "preferredInterchange": 10.0 } }"#,
        ).unwrap();
        let factors: CountryFactors = serde_json::from_str(r#"{"*": 0.6, "no": 1.0}"#).unwrap();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE).with_country_factors(&factors);

        let a = make_stop_place("NSR:StopPlace:337", "T-Centralen", Some("rail"), Some("railStation"));
        let b = make_stop_place("NSR:StopPlace:58293", "Cityterminalen", Some("bus"), Some("busStation"));
        let stop_by_id: HashMap<&str, &StopPlaceXml> =
            HashMap::from([("NSR:StopPlace:337", &a), ("NSR:StopPlace:58293", &b)]);
        let pops = HashMap::from([
            ("NSR:StopPlace:337".to_string(), 250_000_i64),
            ("NSR:StopPlace:58293".to_string(), 1_000_i64),
        ]); // product saturates well above the cap

        let gosp = GroupOfStopPlacesXml {
            id: "NSR:GroupOfStopPlaces:1".to_string(),
            name: Some("Stockholm".to_string()),
            centroid: Some(CentroidXml { location: LocationXml { longitude: 18.0686, latitude: 59.3293 } }),
            members: Some(MembersXml {
                refs: vec![
                    RefAttr { ref_: "NSR:StopPlace:337".to_string() },
                    RefAttr { ref_: "NSR:StopPlace:58293".to_string() },
                ],
            }),
        };

        let result = convert_gosp(&sp, &importance_calc, &gosp, &HashMap::new(), &pops, &stop_by_id, false).unwrap();

        assert_eq!(result.content[0].importance.0, RawNumber::from_f64_6dp(GOSP_IMPORTANCE_CAP * 0.6).0,
            "foreign GoSP importance must be the cap (0.92) times its country factor (0.6)");
    }

    #[test]
    fn convert_stop_place_applies_country_factor() {
        let config = test_config();
        let stop_place = config.stop_place.as_ref().unwrap();
        let factors: CountryFactors = serde_json::from_str(r#"{"se": 0.5}"#).unwrap();
        let plain = ImportanceCalculator::new(&EMPTY_USAGE);
        let scaled = ImportanceCalculator::new(&EMPTY_USAGE).with_country_factors(&factors);
        let zones = HashMap::new();
        let importance = |calc: &ImportanceCalculator, lat: f64, lon: f64| {
            let mut sp = make_stop_place("SSR:StopPlace:1", "Stop", Some("bus"), None);
            sp.centroid = Some(CentroidXml { location: LocationXml { longitude: lon, latitude: lat } });
            let place = convert_stop_place(stop_place, calc, &sp, &HashMap::new(), &zones,
                1_000, &[], &SkipSet::default(), None).unwrap();
            place.content[0].importance.0.parse::<f64>().unwrap()
        };
        let (gothenburg, oslo) = ((57.709, 11.973), (59.911, 10.753));
        assert!((importance(&scaled, gothenburg.0, gothenburg.1) - importance(&plain, gothenburg.0, gothenburg.1) * 0.5).abs() <= 1e-6);
        assert_eq!(importance(&scaled, oslo.0, oslo.1), importance(&plain, oslo.0, oslo.1));
    }

    #[test]
    fn gosp_own_usage_entry_boosts_importance() {
        // The group's own usage entry multiplies the member product, so GoSP ranking
        // doesn't hinge solely on register membership.
        let config = test_config();
        let usage = UsageBoost::from_counts(&[("NSR:GroupOfStopPlaces:174", 10_000)], 0.5, 100);
        let importance_calc = ImportanceCalculator::new(&usage);

        let a = make_stop_place("NSR:StopPlace:30859", "Byparken", Some("tram"), Some("onstreetTram"));
        let stop_by_id: HashMap<&str, &StopPlaceXml> = HashMap::from([("NSR:StopPlace:30859", &a)]);
        let pops = HashMap::from([("NSR:StopPlace:30859".to_string(), 1_000_i64)]);

        let gosp = GroupOfStopPlacesXml {
            id: "NSR:GroupOfStopPlaces:174".to_string(),
            name: Some("Bergen sentrum".to_string()),
            centroid: Some(CentroidXml { location: LocationXml { longitude: 5.33, latitude: 60.39 } }),
            members: Some(MembersXml {
                refs: vec![RefAttr { ref_: "NSR:StopPlace:30859".to_string() }],
            }),
        };

        let result = convert_gosp(
            config.stop_place.as_ref().unwrap(), &importance_calc, &gosp, &HashMap::new(),
            &pops, &stop_by_id, false,
        ).unwrap();

        // factor(10_000) = 1 + 0.5*log10(10_000/100) = 2.0, so importance of 2_000, not 1_000
        let expected = importance_calc.calculate_importance(2_000.0);
        assert!(expected > importance_calc.calculate_importance(1_000.0));
        assert_eq!(result.content[0].importance.0, RawNumber::from_f64_6dp(expected).0,
            "GoSP importance must include the group's own usage boost");
    }

    #[test]
    fn gosp_popularity_floors_when_no_members_resolve() {
        let gosp = GroupOfStopPlacesXml {
            id: "NSR:GroupOfStopPlaces:1".to_string(),
            name: Some("Oslo".to_string()),
            centroid: None,
            members: Some(MembersXml {
                refs: vec![RefAttr { ref_: "NSR:StopPlace:missing".to_string() }],
            }),
        };
        // No resolvable members -> MIN_POPULARITY (1.0), which normalizes to the importance floor.
        assert_eq!(calculate_gosp_popularity(&gosp, &HashMap::new()), 1.0);
    }

    fn group(id: &str, members: &[&str]) -> GroupOfStopPlacesXml {
        GroupOfStopPlacesXml {
            id: format!("NSR:GroupOfStopPlaces:{id}"),
            name: Some(format!("G{id}")),
            centroid: Some(CentroidXml { location: LocationXml { longitude: 10.75, latitude: 59.91 } }),
            members: Some(MembersXml {
                refs: members.iter().map(|m| RefAttr { ref_: format!("NSR:StopPlace:{m}") }).collect(),
            }),
        }
    }

    fn demoted(groups: &[(&GroupOfStopPlacesXml, f64)]) -> Vec<(String, String)> {
        let mut v: Vec<_> = overlapping_secondaries(groups).into_iter()
            .map(|(id, kept)| (id.to_string(), kept.id.clone())).collect();
        v.sort();
        v
    }

    #[test]
    fn overlapping_groups_keep_the_strongest() {
        // Bergen: the hub group outranks the street-stop group it shares two stops with.
        let (hubs, sentrum) = (group("7", &["1", "2", "3"]), group("174", &["2", "3", "4"]));
        assert_eq!(demoted(&[(&hubs, 0.92), (&sentrum, 0.61)]),
            vec![("NSR:GroupOfStopPlaces:174".into(), "NSR:GroupOfStopPlaces:7".into())]);
    }

    #[test]
    fn overlapping_groups_tie_on_members_then_lower_id() {
        // Tønsberg: two groups with identical members and importance.
        let (a, b) = (group("186", &["1", "2"]), group("23", &["1", "2"]));
        assert_eq!(demoted(&[(&a, 0.92), (&b, 0.92)]),
            vec![("NSR:GroupOfStopPlaces:186".into(), "NSR:GroupOfStopPlaces:23".into())]);
        let (small, big) = (group("1", &["1"]), group("2", &["1", "2"]));
        assert_eq!(demoted(&[(&small, 0.5), (&big, 0.5)]),
            vec![("NSR:GroupOfStopPlaces:1".into(), "NSR:GroupOfStopPlaces:2".into())]);
    }

    #[test]
    fn overlap_is_transitive_and_disjoint_groups_stay() {
        let (a, b, c, d) = (group("1", &["1", "2"]), group("2", &["2", "3"]), group("3", &["3", "4"]), group("4", &["9"]));
        assert_eq!(demoted(&[(&a, 0.3), (&b, 0.9), (&c, 0.5), (&d, 0.1)]), vec![
            ("NSR:GroupOfStopPlaces:1".into(), "NSR:GroupOfStopPlaces:2".into()),
            ("NSR:GroupOfStopPlaces:3".into(), "NSR:GroupOfStopPlaces:2".into()),
        ]);
    }

    #[test]
    fn unconvertible_groups_do_not_join_overlap() {
        let (kept, mut nameless, mut nowhere) = (group("1", &["1", "2"]), group("2", &["1", "2", "3"]), group("3", &["2"]));
        nameless.name = None;
        nowhere.centroid = None;
        assert!(demoted(&[(&kept, 0.5), (&nameless, 0.9), (&nowhere, 0.9)]).is_empty());
    }

    #[test]
    fn secondary_gosp_is_floored_and_loses_rank_address() {
        let config = test_config();
        let sp = config.stop_place.as_ref().unwrap();
        let importance_calc = ImportanceCalculator::new(&EMPTY_USAGE);
        let gosp = group("1", &["337"]);
        let pops = HashMap::from([("NSR:StopPlace:337".to_string(), 250_000_i64)]);
        let convert = |secondary| convert_gosp(sp, &importance_calc, &gosp, &HashMap::new(), &pops, &HashMap::new(), secondary)
            .unwrap().content.remove(0);

        let (demoted, kept) = (convert(true), convert(false));
        assert_eq!(demoted.importance.0, RawNumber::from_f64_6dp(SECONDARY_GOSP_IMPORTANCE.max(IMPORTANCE_FLOOR)).0);
        assert_eq!(demoted.rank_address, 0, "forfeits Photon's short-query +0.4 boost");
        assert!(kept.importance.0 != demoted.importance.0);
        assert_eq!(kept.rank_address, sp.group_of_stop_places.rank_address);
    }

    fn stop_importance(hub_cap: Option<f64>) -> f64 {
        let config = test_config();
        let sp = make_stop_place("NSR:StopPlace:1", "S", Some("rail"), Some("railStation"));
        let calc = ImportanceCalculator::new(&EMPTY_USAGE);
        convert_stop_place(config.stop_place.as_ref().unwrap(), &calc, &sp, &HashMap::new(), &HashMap::new(),
            50_000, &[], &SkipSet::default(), hub_cap)
            .unwrap().content[0].importance.0.parse().unwrap()
    }

    #[test]
    fn hub_gains_boost() {
        let own = stop_importance(None);
        assert!((stop_importance(Some(1.0)) - (own + HUB_BOOST)).abs() < 1e-6);
    }

    #[test]
    fn hub_lift_stops_at_cap() {
        let cap = stop_importance(None) + 0.05;
        assert!((stop_importance(Some(cap)) - cap).abs() < 1e-6);
    }

    #[test]
    fn hub_lift_never_lowers() {
        assert_eq!(stop_importance(Some(0.01)), stop_importance(None));
    }

    #[test]
    fn hub_caps_skip_secondaries_and_ignore_country_factor() {
        let (kept, secondary) = (group("1", &["1"]), group("2", &["2"]));
        let pops = HashMap::from([
            ("NSR:StopPlace:1".to_string(), 1_000_000_000_i64),
            ("NSR:StopPlace:2".to_string(), 1_000_000_000_i64),
        ]);
        let factors: CountryFactors = serde_json::from_str(r#"{"no": 0.5}"#).unwrap();
        let calc = ImportanceCalculator::new(&EMPTY_USAGE).with_country_factors(&factors);
        let secondaries = HashMap::from([(secondary.id.as_str(), &kept)]);

        let caps = hub_caps(&calc, &[(&kept, 0.46), (&secondary, 0.46)], &secondaries, &pops);
        assert_eq!(caps.len(), 1);
        assert!((caps["NSR:StopPlace:1"] - (GOSP_IMPORTANCE_CAP - HUB_BOOST)).abs() < 1e-9);
    }

    #[test]
    fn hub_types_include_children() {
        let rail = make_stop_place("NSR:StopPlace:1", "Bergen stasjon", Some("rail"), Some("railStation"));
        let street = make_stop_place("NSR:StopPlace:2", "Torget", Some("bus"), Some("onstreetBus"));
        let parent = make_stop_place("NSR:StopPlace:3", "Hub", None, None);
        assert!(is_hub(&rail, &[]));
        assert!(!is_hub(&street, &[]));
        assert!(is_hub(&parent, &[&rail]));
    }

    #[test]
    fn lift_hubs_lifts_hub_members_only() {
        let stop = |id: &str, kind: &str, parent: &str| format!(
            r#"<StopPlace id="{id}"><Name>{id}</Name><Centroid><Location><Longitude>10.7</Longitude>
            <Latitude>59.9</Latitude></Location></Centroid><StopPlaceType>{kind}</StopPlaceType>{parent}</StopPlace>"#);
        let xml = [
            stop("NSR:StopPlace:1", "", ""),
            stop("NSR:StopPlace:2", "railStation", r#"<ParentSiteRef ref="NSR:StopPlace:1"/>"#),
            stop("NSR:StopPlace:3", "onstreetBus", ""),
            stop("NSR:StopPlace:4", "railStation", ""),
            r#"<GroupOfStopPlaces id="NSR:GroupOfStopPlaces:1"><Name>G</Name><Centroid><Location>
            <Longitude>10.7</Longitude><Latitude>59.9</Latitude></Location></Centroid><members>
            <StopPlaceRef ref="NSR:StopPlace:1"/><StopPlaceRef ref="NSR:StopPlace:3"/>
            <StopPlaceRef ref="NSR:StopPlace:4"/></members></GroupOfStopPlaces>"#.into(),
        ].concat();
        let input = std::env::temp_dir().join("test_lift_hubs.xml");
        std::fs::write(&input, format!("<root>{xml}</root>")).unwrap();
        let importances = |lift: bool| {
            let mut config = test_config();
            config.stop_place.as_mut().unwrap().group_of_stop_places.lift_hubs = lift;
            let output = std::env::temp_dir().join(format!("test_lift_hubs_{lift}.ndjson"));
            convert_all(&config, &input, &output, false, &UsageBoost::empty(), &SkipSet::default()).unwrap();
            let content = std::fs::read_to_string(&output).unwrap();
            let _ = std::fs::remove_file(&output);
            ["NSR:StopPlace:1", "NSR:StopPlace:3", "NSR:GroupOfStopPlaces:1"].map(|id| {
                let line: serde_json::Value = serde_json::from_str(stop_line(&content, id)).unwrap();
                line["content"][0]["importance"].as_f64().unwrap()
            })
        };
        let ([hub, street, group], [hub_lifted, street_lifted, group_lifted]) = (importances(false), importances(true));
        assert!(hub_lifted > hub, "parent is a hub through its rail child");
        assert_eq!(street_lifted, street);
        assert_eq!(group_lifted, group);
        let _ = std::fs::remove_file(&input);
    }

    #[test]
    fn output_has_valid_json_on_each_line() {
        let config = test_config();
        let input = test_data_path("stopPlaces.xml");
        let output = std::env::temp_dir().join("test_convert_valid_json.ndjson");
        convert_all(&config, &input, &output, false, &UsageBoost::empty(), &SkipSet::default()).unwrap();
        let lines: Vec<String> = std::fs::read_to_string(&output).unwrap().lines().map(String::from).collect();
        assert!(!lines.is_empty());
        for line in &lines {
            assert!(line.starts_with('{'));
            assert!(line.ends_with('}'));
        }
        let _ = std::fs::remove_file(&output);
    }

    #[test]
    fn all_stop_places_have_coordinates() {
        let config = test_config();
        let input = test_data_path("stopPlaces.xml");
        let output = std::env::temp_dir().join("test_convert_coords.ndjson");
        convert_all(&config, &input, &output, false, &UsageBoost::empty(), &SkipSet::default()).unwrap();
        let lines: Vec<String> = std::fs::read_to_string(&output).unwrap().lines()
            .filter(|l| l.contains("NSR:StopPlace:"))
            .map(String::from).collect();
        assert!(!lines.is_empty());
        for line in &lines {
            assert!(line.contains("\"centroid\":["));
        }
        let _ = std::fs::remove_file(&output);
    }

    #[test]
    fn fare_zones_come_from_nsr_refs() {
        let config = test_config();
        let input = test_data_path("stopPlaces.xml");
        let output = std::env::temp_dir().join("test_convert_fare_zones.ndjson");
        convert_all(&config, &input, &output, false, &UsageBoost::empty(), &SkipSet::default()).unwrap();
        let content = std::fs::read_to_string(&output).unwrap();
        // Sorted and deduped: Nyland lists 99 first and twice.
        let nyland = stop_line(&content, "NSR:StopPlace:305");
        assert!(nyland.contains("\"fare_zones\":\"RUT:FareZone:4;RUT:FareZone:99\""), "got: {nyland}");
        assert!(nyland.contains("\"tariff_zones\":\"RUT:TariffZone:1\""), "got: {nyland}");
        // Authorities come from the input's FareFrame.
        assert!(content.contains("fare_zone_authority.RUT.Authority.RUT_ID"));
        assert!(content.contains("fare_zone_authority.FIN.Authority.FIN_ID"));
        // The FareFrame declares no zone for RUT:FareZone:99, so that ref stays authority-less.
        assert!(!content.contains("fare_zone_authority.RUT.Authority.RUT\""));
        let _ = std::fs::remove_file(&output);
    }

    #[test]
    fn multimodal_parent_inherits_its_children_fare_zones() {
        let config = test_config();
        let input = test_data_path("stopPlaces.xml");
        let output = std::env::temp_dir().join("test_convert_parent_zones.ndjson");
        convert_all(&config, &input, &output, false, &UsageBoost::empty(), &SkipSet::default()).unwrap();
        let content = std::fs::read_to_string(&output).unwrap();

        // The hub carries no refs of its own; both zones come from its two children.
        let hub = stop_line(&content, "NSR:StopPlace:59650");
        assert!(hub.contains("\"fare_zones\":\"RUT:FareZone:4;RUT:FareZone:99\""), "got: {hub}");
        assert!(hub.contains("fare_zone_id.RUT.FareZone.99"));

        // Downward only: 59649 must not pick up sibling 305's zones through the parent.
        let sibling = stop_line(&content, "NSR:StopPlace:59649");
        assert!(!sibling.contains("FareZone:99"), "got: {sibling}");
        let _ = std::fs::remove_file(&output);
    }

    #[test]
    fn warns_only_without_any_fare_zone_refs() {
        let xml = std::fs::read_to_string(test_data_path("stopPlaces.xml")).unwrap();
        let mut parsed = parse_netex(&xml).unwrap();
        assert!(no_fare_zones_warning(&parsed).is_none());

        // The shape of the sweden/denmark runs.
        for sp in &mut parsed.stop_places {
            sp.tariff_zones = None;
        }
        assert!(no_fare_zones_warning(&parsed).is_some());
    }

    #[test]
    fn tariff_and_fare_zone_ids_indexed_under_distinct_prefixes() {
        let config = test_config();
        let input = test_data_path("stopPlaces.xml");
        let output = std::env::temp_dir().join("test_convert_zone_id_split.ndjson");
        convert_all(&config, &input, &output, false, &UsageBoost::empty(), &SkipSet::default()).unwrap();
        let content = std::fs::read_to_string(&output).unwrap();
        // NSR's <TariffZoneRef>s land under tariff_zone_id.
        assert!(content.contains("tariff_zone_id.RUT.TariffZone.1"));
        assert!(content.contains("tariff_zone_id.FIN.TariffZone.54540"));
        // :FareZone: refs share the element but land under fare_zone_id.
        assert!(content.contains("fare_zone_id.RUT.FareZone.4"));
        assert!(content.contains("fare_zone_id.FIN.FareZone.31"));
        assert!(!content.contains("tariff_zone_id.RUT.FareZone"));
        assert!(!content.contains("tariff_zone_id.FIN.FareZone"));
        let _ = std::fs::remove_file(&output);
    }

    #[test]
    fn stop_place_with_bus_submode_has_transport_mode_in_output() {
        let config = test_config();
        let input = test_data_path("stopPlaces.xml");
        let output = std::env::temp_dir().join("test_convert_transport_mode.ndjson");
        convert_all(&config, &input, &output, false, &UsageBoost::empty(), &SkipSet::default()).unwrap();
        let content = std::fs::read_to_string(&output).unwrap();
        assert!(content.contains("\"transport_mode\":\"bus:localBus\""));
        let _ = std::fs::remove_file(&output);
    }

    #[test]
    fn stop_places_have_county_gid_and_locality_gid() {
        let config = test_config();
        let input = test_data_path("stopPlaces.xml");
        let output = std::env::temp_dir().join("test_convert_gid.ndjson");
        convert_all(&config, &input, &output, false, &UsageBoost::empty(), &SkipSet::default()).unwrap();
        let content = std::fs::read_to_string(&output).unwrap();
        assert!(content.contains("county_gid.KVE"));
        assert!(content.contains("locality_gid.KVE"));
        let _ = std::fs::remove_file(&output);
    }

    #[test]
    fn usage_csv_lifts_named_stop_importance() {
        let config = test_config();
        let input = test_data_path("stopPlaces.xml");

        let baseline_out = std::env::temp_dir().join("test_usage_baseline.ndjson");
        convert_all(&config, &input, &baseline_out, false, &UsageBoost::empty(), &SkipSet::default()).unwrap();
        let baseline = std::fs::read_to_string(&baseline_out).unwrap();
        let _ = std::fs::remove_file(&baseline_out);

        let csv = std::env::temp_dir().join("test_usage_boost_input.csv");
        std::fs::write(&csv, "id;name;usage\nNSR:StopPlace:56697;Oslo S;5000000\n").unwrap();
        let usage = UsageBoost::load(Some(&csv), crate::common::usage::DEFAULT_ALPHA, crate::common::usage::DEFAULT_USAGE_FLOOR).unwrap();
        let boosted_out = std::env::temp_dir().join("test_usage_boosted.ndjson");
        convert_all(&config, &input, &boosted_out, false, &usage, &SkipSet::default()).unwrap();
        let boosted = std::fs::read_to_string(&boosted_out).unwrap();
        let _ = std::fs::remove_file(&boosted_out);
        let _ = std::fs::remove_file(&csv);

        let pick = |s: &str| -> f64 {
            let line = s.lines()
                .find(|l| l.contains("\"place_id\"") && l.contains("NSR:StopPlace:56697"))
                .expect("stop in output");
            let key = "\"importance\":";
            let i = line.find(key).expect("importance field") + key.len();
            let rest = &line[i..];
            let end = rest.find(|c: char| c != '.' && !c.is_ascii_digit()).unwrap_or(rest.len());
            rest[..end].parse().unwrap()
        };
        assert!(pick(&boosted) > pick(&baseline),
            "boosted importance {} should exceed baseline {}", pick(&boosted), pick(&baseline));
    }
}
