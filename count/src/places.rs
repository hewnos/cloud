//! Where a network address is, as far as the town, looked up on this
//! machine so that the address itself never has to leave it.
//!
//! The list is DB-IP's free city list (IP Geolocation by DB-IP,
//! https://db-ip.com, CC BY 4.0), in MaxMind's file format. It names
//! regions in English without their short codes, and the analytics
//! service wants the code, so `regions.tsv` (from the iso-codes
//! project's ISO 3166-2 list, LGPL-2.1-or-later) gives the code where
//! the name is the same. Where it is not, the region is left out.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;

use maxminddb::{Mmap, Reader, geoip2};

/// Where a visitor is. Every part may be empty.
#[derive(Debug, Default, PartialEq, Eq, Clone)]
pub struct Place {
    /// Two lowercase letters.
    pub country: String,
    /// The region's short code, such as CA for California.
    pub region: String,
    pub city: String,
    /// The town's own position, not the visitor's: two decimals.
    pub latitude: String,
    pub longitude: String,
}

pub struct Places {
    list: Option<Reader<Mmap>>,
    regions: HashMap<(String, String), &'static str>,
}

fn clean(s: &str, most: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(most).collect()
}

impl Places {
    /// Without a list: every place is empty.
    pub fn none() -> Places {
        Places { list: None, regions: HashMap::new() }
    }

    pub fn open(file: &Path) -> Result<Places, String> {
        // SAFETY: nobody changes the list in place. `deploy/hewn-count-places`
        // puts a new file under the name in one step, and this one stays as it
        // is until the service starts again.
        #[allow(unsafe_code)]
        let list = unsafe { Reader::open_mmap(file) }.map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        Ok(Places { list: Some(list), regions: regions() })
    }

    /// The code of a region of a country, by its English name.
    pub fn region(&self, country: &str, name: &str) -> &'static str {
        self.regions.get(&(country.to_owned(), name.to_lowercase())).copied().unwrap_or("")
    }

    pub fn of(&self, address: &str) -> Place {
        let (Some(list), Ok(ip)) = (&self.list, address.parse::<IpAddr>()) else { return Place::default() };
        let Ok(Some(found)) = list.lookup(ip).and_then(|found| found.decode::<geoip2::City>()) else { return Place::default() };
        let country = found.country.iso_code.filter(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_alphabetic())).map(str::to_ascii_lowercase).unwrap_or_default();
        if country.is_empty() || country == "zz" {
            return Place::default();
        }
        let english = |names: geoip2::Names| names.english.map(|s| clean(s, 100)).unwrap_or_default();
        let region = found.subdivisions.into_iter().next().map(|s| match s.iso_code {
            Some(code) if code.len() <= 3 => code.to_owned(),
            _ => self.region(&country, &english(s.names)).to_owned(),
        });
        let city = english(found.city.names);
        let position = found.location.latitude.zip(found.location.longitude).filter(|_| !city.is_empty());
        Place {
            country,
            region: region.unwrap_or_default(),
            city,
            latitude: position.map(|p| format!("{:.2}", p.0)).unwrap_or_default(),
            longitude: position.map(|p| format!("{:.2}", p.1)).unwrap_or_default(),
        }
    }
}

fn regions() -> HashMap<(String, String), &'static str> {
    include_str!("regions.tsv")
        .lines()
        .filter_map(|l| {
            let mut p = l.split('\t');
            Some(((p.next()?.to_owned(), p.next()?.to_owned()), p.next()?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_region_gets_its_code_by_name_and_only_in_its_own_country() {
        let p = Places { list: None, regions: regions() };
        assert_eq!(p.region("us", "California"), "CA");
        assert_eq!(p.region("gb", "England"), "ENG");
        assert_eq!(p.region("de", "California"), "");
        assert_eq!(p.region("de", "Hesse"), "");
        assert_eq!(Places::none().of("8.8.8.8"), Place::default());
        assert_eq!(p.of("not an address"), Place::default());
    }

    /// With the real list at hand: `HEWN_TEST_PLACES=/path/to/city.mmdb cargo test`.
    #[test]
    fn the_real_list_knows_a_well_known_address() {
        let Ok(file) = std::env::var("HEWN_TEST_PLACES") else { return };
        let p = Places::open(Path::new(&file)).unwrap();
        let place = p.of("8.8.8.8");
        assert_eq!((place.country.as_str(), place.region.as_str(), place.city.as_str()), ("us", "CA", "Mountain View"));
        assert!(place.latitude.starts_with("37.") && place.latitude.len() == 5, "{place:?}");
        assert_eq!(p.of("::ffff:8.8.8.8").country, "us");
        assert_eq!(p.of("10.1.2.3"), Place::default());
        assert!(!p.of("2a00:1450:4001:81b::200e").city.is_empty());
    }
}
