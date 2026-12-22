//! Weather for the dashboard, after Caelestia's weather service: current
//! conditions from Open-Meteo (free, no account).
//!
//! The place comes from `shell.json` `services.weatherLocation` (a city, or
//! `"lat,lon"`), else from Windows' own location service, which follows the
//! Windows location privacy switch. Unlike Caelestia there is no lookup by
//! IP address. Only coordinates, or the configured city name, leave the PC.
//! Fetched on a worker thread when the dashboard opens and the last reading
//! is over an hour old; nothing runs in the background otherwise.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;
use windows::Devices::Geolocation::Geolocator;
use windows::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
};
use windows::core::{PCWSTR, w};
use windows_future::AsyncStatus;

const REFRESH: Duration = Duration::from_secs(60 * 60);
/// After a failure, wait this long before trying again.
const RETRY: Duration = Duration::from_secs(5 * 60);
const HOST_FORECAST: &str = "api.open-meteo.com";
const HOST_GEOCODE: &str = "geocoding-api.open-meteo.com";

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Weather {
    pub(crate) temperature: f32,
    pub(crate) fahrenheit: bool,
    /// WMO weather code, as Open-Meteo reports it.
    pub(crate) code: u16,
    pub(crate) feels_like: Option<f32>,
    /// Relative humidity in percent.
    pub(crate) humidity: Option<u8>,
    /// Wind speed in km/h, or mph with Fahrenheit.
    pub(crate) wind: Option<f32>,
    /// Today first, up to 7 days.
    pub(crate) days: Vec<Day>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Day {
    /// 0 = Sunday.
    pub(crate) weekday: u8,
    pub(crate) code: u16,
    pub(crate) high: f32,
    pub(crate) low: f32,
}

impl Weather {
    pub(crate) fn temperature_text(&self) -> String {
        format!(
            "{:.0}\u{00B0}{}",
            self.temperature,
            if self.fahrenheit { 'F' } else { 'C' }
        )
    }

    pub(crate) fn description(&self) -> &'static str {
        describe(self.code)
    }
}

struct State {
    latest: Option<Weather>,
    /// When the last fetch finished, either way.
    fetched: Option<Instant>,
    ok: bool,
    running: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    latest: None,
    fetched: None,
    ok: false,
    running: false,
});

/// The last reading, if any.
pub(crate) fn latest() -> Option<Weather> {
    STATE.lock().ok().and_then(|s| s.latest.clone())
}

#[cfg(test)]
pub(super) fn set_sample(weather: Weather) {
    STATE.lock().unwrap().latest = Some(weather);
}

/// Starts a fetch when none is running and the last one is stale. The open
/// dashboard redraws every second, so it picks the result up by itself.
pub(crate) fn refresh_if_stale(settings: Option<Value>) {
    {
        let Ok(mut s) = STATE.lock() else { return };
        let wait = if s.ok { REFRESH } else { RETRY };
        if s.running || s.fetched.is_some_and(|t| t.elapsed() < wait) {
            return;
        }
        s.running = true;
    }
    std::thread::spawn(move || {
        let result = fetch(settings.as_ref());
        if let Ok(mut s) = STATE.lock() {
            s.running = false;
            s.fetched = Some(Instant::now());
            s.ok = result.is_ok();
            if let Ok(w) = result {
                s.latest = Some(w);
            }
        }
    });
}

fn fetch(settings: Option<&Value>) -> Result<Weather, String> {
    let location = settings
        .and_then(|v| v.pointer("/services/weatherLocation"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let fahrenheit = settings
        .and_then(|v| v.pointer("/services/weatherUnits"))
        .and_then(Value::as_str)
        .is_some_and(|u| u.to_ascii_lowercase().starts_with('f'));
    let (lat, lon) = match location {
        Some(place) => match parse_coords(place) {
            Some(c) => c,
            None => geocode(place)?,
        },
        None => windows_location()?,
    };
    let unit = if fahrenheit {
        "&temperature_unit=fahrenheit&wind_speed_unit=mph"
    } else {
        ""
    };
    let path = format!(
        "/v1/forecast?latitude={lat:.3}&longitude={lon:.3}\
         &current=temperature_2m,weather_code,apparent_temperature,relative_humidity_2m,wind_speed_10m\
         &daily=weather_code,temperature_2m_max,temperature_2m_min&forecast_days=7&timezone=auto{unit}"
    );
    let body: Value =
        serde_json::from_str(&https_get(HOST_FORECAST, &path)?).map_err(|e| e.to_string())?;
    parse_forecast(&body, fahrenheit).ok_or_else(|| "unexpected forecast".to_owned())
}

fn parse_coords(text: &str) -> Option<(f64, f64)> {
    let (a, b) = text.split_once(',')?;
    let lat: f64 = a.trim().parse().ok()?;
    let lon: f64 = b.trim().parse().ok()?;
    ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)).then_some((lat, lon))
}

fn parse_forecast(body: &Value, fahrenheit: bool) -> Option<Weather> {
    let current = body.get("current")?;
    let num = |key: &str| current.get(key).and_then(Value::as_f64).map(|v| v as f32);
    Some(Weather {
        temperature: num("temperature_2m")?,
        fahrenheit,
        code: u16::try_from(current.get("weather_code")?.as_u64()?).ok()?,
        feels_like: num("apparent_temperature"),
        humidity: num("relative_humidity_2m").map(|h| h.clamp(0.0, 100.0) as u8),
        wind: num("wind_speed_10m"),
        days: body.get("daily").map(parse_days).unwrap_or_default(),
    })
}

/// The daily forecast; days with a missing field are left out.
fn parse_days(daily: &Value) -> Vec<Day> {
    let list = |key: &str| {
        daily
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let (dates, codes, highs, lows) = (
        list("time"),
        list("weather_code"),
        list("temperature_2m_max"),
        list("temperature_2m_min"),
    );
    dates
        .iter()
        .zip(codes.iter().zip(highs.iter().zip(lows.iter())))
        .filter_map(|(date, (code, (high, low)))| {
            Some(Day {
                weekday: weekday_of(date.as_str()?)?,
                code: u16::try_from(code.as_u64()?).ok()?,
                high: high.as_f64()? as f32,
                low: low.as_f64()? as f32,
            })
        })
        .collect()
}

/// Day of the week of a `YYYY-MM-DD` date; 0 = Sunday.
fn weekday_of(date: &str) -> Option<u8> {
    let mut parts = date.split('-').map(str::parse::<i32>);
    let (y, m, d) = (
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    );
    weekday(y, m, d)
}

/// 0 = Sunday, for a date in the Gregorian calendar.
pub(super) fn weekday(mut y: i32, m: i32, d: i32) -> Option<u8> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Sakamoto's method.
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    if m < 3 {
        y -= 1;
    }
    Some(((y + y / 4 - y / 100 + y / 400 + T[(m - 1) as usize] + d) % 7) as u8)
}

fn geocode(place: &str) -> Result<(f64, f64), String> {
    let path = format!("/v1/search?count=1&format=json&name={}", url_encode(place));
    let body: Value =
        serde_json::from_str(&https_get(HOST_GEOCODE, &path)?).map_err(|e| e.to_string())?;
    let hit = body
        .pointer("/results/0")
        .ok_or_else(|| format!("no place called {place}"))?;
    Ok((
        hit.get("latitude")
            .and_then(Value::as_f64)
            .ok_or("no latitude")?,
        hit.get("longitude")
            .and_then(Value::as_f64)
            .ok_or("no longitude")?,
    ))
}

pub(super) fn url_encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Windows' location, which is refused while its privacy switch is off.
fn windows_location() -> Result<(f64, f64), String> {
    let _com =
        crate::apartment::Apartment::new(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED).ok();
    let err = |e: windows::core::Error| format!("Windows location unavailable: {}", e.message());
    let op = Geolocator::new()
        .and_then(|g| g.GetGeopositionAsync())
        .map_err(err)?;
    // There is no blocking get(); poll for up to 15 s on this worker thread.
    for _ in 0..150 {
        match op.Status().map_err(err)? {
            AsyncStatus::Completed => {
                let p = op
                    .GetResults()
                    .and_then(|r| r.Coordinate())
                    .and_then(|c| c.Point())
                    .and_then(|p| p.Position())
                    .map_err(err)?;
                return Ok((p.Latitude, p.Longitude));
            }
            AsyncStatus::Started => std::thread::sleep(Duration::from_millis(100)),
            _ => return Err("Windows location is off or refused".to_owned()),
        }
    }
    Err("Windows location timed out".to_owned())
}

/// A WinHTTP handle, closed on drop.
struct Handle(*mut core::ffi::c_void);

impl Handle {
    fn new(raw: *mut core::ffi::c_void, what: &str) -> Result<Self, String> {
        if raw.is_null() {
            Err(format!("{what} failed"))
        } else {
            Ok(Self(raw))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

/// GET over HTTPS through WinHTTP (system proxy settings apply).
pub(super) fn https_get(host: &str, path: &str) -> Result<String, String> {
    let host_w = crate::win_util::encode_wide(host);
    let path_w = crate::win_util::encode_wide(path);
    unsafe {
        let session = Handle::new(
            WinHttpOpen(
                w!("Termielle"),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ),
            "WinHttpOpen",
        )?;
        let _ = WinHttpSetTimeouts(session.0, 5_000, 5_000, 5_000, 10_000);
        let connect = Handle::new(
            WinHttpConnect(
                session.0,
                PCWSTR(host_w.as_ptr()),
                INTERNET_DEFAULT_HTTPS_PORT,
                0,
            ),
            "WinHttpConnect",
        )?;
        let request = Handle::new(
            WinHttpOpenRequest(
                connect.0,
                w!("GET"),
                PCWSTR(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            ),
            "WinHttpOpenRequest",
        )?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(|e| e.message())?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(|e| e.message())?;
        let mut status = 0u32;
        let mut len = 4u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &raw mut len,
            std::ptr::null_mut(),
        )
        .map_err(|e| e.message())?;
        if status != 200 {
            return Err(format!("{host} answered {status}"));
        }
        let mut body = Vec::new();
        loop {
            let mut available = 0u32;
            WinHttpQueryDataAvailable(request.0, &raw mut available).map_err(|e| e.message())?;
            if available == 0 || body.len() > 1 << 20 {
                break;
            }
            let start = body.len();
            body.resize(start + available as usize, 0);
            let mut read = 0u32;
            WinHttpReadData(
                request.0,
                body[start..].as_mut_ptr().cast(),
                available,
                &raw mut read,
            )
            .map_err(|e| e.message())?;
            body.truncate(start + read as usize);
        }
        String::from_utf8(body).map_err(|e| e.to_string())
    }
}

/// Short wording for WMO weather codes.
pub(crate) fn describe(code: u16) -> &'static str {
    match code {
        0 => "Clear",
        1 => "Mostly clear",
        2 => "Partly cloudy",
        3 => "Overcast",
        45 | 48 => "Fog",
        51..=57 => "Drizzle",
        61..=67 => "Rain",
        71..=77 => "Snow",
        80..=82 => "Showers",
        85 | 86 => "Snow showers",
        95..=99 => "Thunderstorm",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_places_forecasts_and_codes() {
        assert_eq!(parse_coords(" 48.85, 2.35 "), Some((48.85, 2.35)));
        assert_eq!(parse_coords("Paris"), None);
        assert_eq!(parse_coords("95,0"), None, "latitude out of range");
        assert_eq!(url_encode("São Paulo"), "S%C3%A3o%20Paulo");
        let body: Value =
            serde_json::from_str(r#"{"current":{"temperature_2m":21.4,"weather_code":2}}"#)
                .unwrap();
        let w = parse_forecast(&body, false).unwrap();
        assert_eq!(w.temperature_text(), "21\u{00B0}C");
        assert_eq!(w.description(), "Partly cloudy");
        assert!(parse_forecast(&serde_json::json!({}), false).is_none());
        assert!(w.days.is_empty() && w.humidity.is_none());
    }

    #[test]
    fn reads_the_daily_forecast_with_weekdays() {
        assert_eq!(weekday_of("2026-12-16"), Some(3), "a Wednesday");
        assert_eq!(weekday_of("2028-02-29"), Some(2), "a Tuesday");
        assert_eq!(weekday_of("2026-13-01"), None);
        let body: Value = serde_json::from_str(
            r#"{"current":{"temperature_2m":5,"weather_code":61,"apparent_temperature":2.5,"relative_humidity_2m":88,"wind_speed_10m":14.2},
                "daily":{"time":["2026-12-16","2026-12-17"],"weather_code":[61,3],"temperature_2m_max":[7.1,6],"temperature_2m_min":[1,null]}}"#,
        )
        .unwrap();
        let w = parse_forecast(&body, false).unwrap();
        assert_eq!(
            (w.feels_like, w.humidity, w.wind),
            (Some(2.5), Some(88), Some(14.2))
        );
        assert_eq!(
            w.days,
            vec![Day {
                weekday: 3,
                code: 61,
                high: 7.1,
                low: 1.0
            }],
            "a day with a missing low is left out"
        );
    }
}
