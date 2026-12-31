use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::ssrf::{FetchOptions, NetError, fetch_http_manual_redirects};

pub fn is_latin_city_name(city: &str) -> bool {
    let name = city.trim();
    !name.is_empty()
        && name.chars().any(|c| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphabetic() || c.is_ascii_whitespace() || matches!(c, ',' | '.' | '\'' | '-'))
}

async fn query_openweathermap(
    city: &str,
    api_key: &str,
    base_url_override: Option<&str>,
    allow_private: bool,
    cancel: &CancellationToken,
) -> Result<String, NetError> {
    if cancel.is_cancelled() {
        return Err(NetError::Cancelled);
    }
    let base = base_url_override
        .unwrap_or("https://api.openweathermap.org")
        .trim_end_matches('/');
    let encoded_city: String = url::form_urlencoded::byte_serialize(city.as_bytes()).collect();
    let curr_url = format!(
        "{base}/data/2.5/weather?q={encoded_city}&appid={api_key}&units=metric&lang=zh_cn"
    );
    let mut opts = FetchOptions {
        timeout_ms: 10_000,
        cancel: cancel.clone(),
        ..Default::default()
    };
    opts.policy.allow_private_network = allow_private;

    let curr_res = match fetch_http_manual_redirects(&curr_url, &opts).await {
        Ok(r) => r,
        Err(NetError::Cancelled) => return Err(NetError::Cancelled),
        Err(e) => return Ok(format!("\n\n【OpenWeatherMap 查询失败】网络异常：{e}\n")),
    };
    let Ok(curr_data) = serde_json::from_slice::<Value>(&curr_res.bytes) else {
        return Ok("\n\n【OpenWeatherMap 查询失败】响应 JSON 解析失败\n".into());
    };
    let cod_ok = curr_data["cod"].as_i64() == Some(200) || curr_data["cod"].as_str() == Some("200");
    if !cod_ok {
        let msg = curr_data["message"].as_str().unwrap_or("未知错误");
        return Ok(format!("\n\n【OpenWeatherMap 查询失败】{msg}\n"));
    }

    let name = curr_data["name"].as_str().unwrap_or(city);
    let country = curr_data["sys"]["country"].as_str().unwrap_or("");
    let temp = curr_data["main"]["temp"].as_f64().unwrap_or(0.0).round() as i64;
    let feels = curr_data["main"]["feels_like"].as_f64().unwrap_or(0.0).round() as i64;
    let humidity = curr_data["main"]["humidity"].as_i64().unwrap_or(0);
    let desc = curr_data["weather"][0]["description"].as_str().unwrap_or("未知");
    let wind = curr_data["wind"]["speed"].as_f64().unwrap_or(0.0);
    let pressure = curr_data["main"]["pressure"].as_i64().unwrap_or(0);

    let mut text = format!(
        "\n\n【以下是从 OpenWeatherMap 获取的天气数据：】\n\n\
         城市：{name}（{country}）\n\
         \x20  温度：{temp}℃（体感 {feels}℃）\n\
         \x20  湿度：{humidity}%\n\
         \x20  天气：{desc}\n\
         \x20  风速：{wind} m/s\n\
         \x20  气压：{pressure} hPa\n"
    );

    let fc_url = format!(
        "{base}/data/2.5/forecast?q={encoded_city}&appid={api_key}&units=metric&lang=zh_cn&cnt=16"
    );
    match fetch_http_manual_redirects(&fc_url, &opts).await {
        Ok(fc_res) => {
            if let Ok(fc_data) = serde_json::from_slice::<Value>(&fc_res.bytes)
                && fc_data["cod"].as_str() == Some("200")
                && let Some(list) = fc_data["list"].as_array()
            {
                text.push_str("\n未来预报（每3小时）：\n");
                for item in list {
                    let dt = item["dt_txt"].as_str().unwrap_or("");
                    let w = item["weather"][0]["description"].as_str().unwrap_or("");
                    let t = item["main"]["temp"].as_f64().unwrap_or(0.0).round() as i64;
                    text.push_str(&format!("   {dt} | {w} | {t}℃\n"));
                }
            }
        }
        Err(NetError::Cancelled) => return Err(NetError::Cancelled),
        Err(e) => {
            warn!(error = %e, "OpenWeatherMap forecast failed; keeping current weather");
        }
    }

    text.push_str("\n【天气数据结束】\n");
    Ok(text)
}

fn format_amap_forecasts(forecasts: &Value) -> Option<String> {
    let casts = forecasts["casts"].as_array()?;
    if casts.is_empty() {
        return None;
    }
    let city = forecasts["city"].as_str().unwrap_or("");
    let prov = forecasts["province"].as_str().unwrap_or("");
    let mut text = format!("\n\n【以下是从高德地图获取的天气预报数据：】\n\n城市：{city}（{prov}）\n");
    for day in casts {
        let date = day["date"].as_str().unwrap_or("");
        let week = day["week"].as_str().unwrap_or("");
        let dw = day["dayweather"].as_str().unwrap_or("");
        let dt = day["daytemp"].as_str().unwrap_or("");
        let dwind = day["daywind"].as_str().unwrap_or("");
        let dp = day["daypower"].as_str().unwrap_or("");
        let nw = day["nightweather"].as_str().unwrap_or("");
        let nt = day["nighttemp"].as_str().unwrap_or("");
        let nwind = day["nightwind"].as_str().unwrap_or("");
        let np = day["nightpower"].as_str().unwrap_or("");
        text.push_str(&format!(
            "\n{date} 星期{week}\n   白天：{dw}，{dt}℃，{dwind}风 {dp}级\n   夜间：{nw}，{nt}℃，{nwind}风 {np}级\n"
        ));
    }
    text.push_str("\n【天气数据结束】\n");
    Some(text)
}

fn format_amap_live(live: &Value) -> String {
    let city = live["city"].as_str().unwrap_or("");
    let prov = live["province"].as_str().unwrap_or("");
    let temp = live["temperature"].as_str().unwrap_or("");
    let hum = live["humidity"].as_str().unwrap_or("");
    let weather = live["weather"].as_str().unwrap_or("");
    let wd = live["winddirection"].as_str().unwrap_or("");
    let wp = live["windpower"].as_str().unwrap_or("");
    let rt = live["reporttime"].as_str().unwrap_or("");
    format!(
        "\n\n【以下是从高德地图获取的实时天气数据：】\n\n\
         城市：{city}（{prov}）\n\
         \x20  温度：{temp}℃（湿度 {hum}%）\n\
         \x20  天气：{weather}\n\
         \x20  风向风力：{wd}风 {wp}级\n\
         \x20  更新时间：{rt}\n\
         \n【天气数据结束】\n"
    )
}

/// Queries weather with AMap 3-step pipeline + OpenWeatherMap fallback (Latin cities route straight to OWM).
pub async fn query_weather(
    city: &str,
    amap_key: Option<&str>,
    owm_key: Option<&str>,
    amap_base_override: Option<&str>,
    owm_base_override: Option<&str>,
    cancel: &CancellationToken,
) -> Result<String, NetError> {
    if cancel.is_cancelled() {
        return Err(NetError::Cancelled);
    }
    let amap = amap_key.map(str::trim).filter(|s| !s.is_empty());
    let owm = owm_key.map(str::trim).filter(|s| !s.is_empty());
    if amap.is_none() && owm.is_none() {
        return Ok("\n\n【天气查询失败】未配置任何天气 API Key，请联系管理员。\n".into());
    }
    let city_name = city.trim();
    if city_name.is_empty() {
        return Ok("\n\n【天气查询失败】未指定城市名称。\n".into());
    }

    let allow_private = amap_base_override.is_some() || owm_base_override.is_some();

    if let Some(owm_k) = owm
        && is_latin_city_name(city_name)
    {
        info!(city = %city_name, "detected Latin/international city; routing directly to OpenWeatherMap");
        return query_openweathermap(city_name, owm_k, owm_base_override, allow_private, cancel)
            .await;
    }

    if let Some(amap_k) = amap {
        let base = amap_base_override
            .unwrap_or("https://restapi.amap.com")
            .trim_end_matches('/');
        let encoded_city: String =
            url::form_urlencoded::byte_serialize(city_name.as_bytes()).collect();
        let mut opts = FetchOptions {
            timeout_ms: 10_000,
            cancel: cancel.clone(),
            ..Default::default()
        };
        opts.policy.allow_private_network = allow_private;

        let fetch_json = |url: String, timeout_ms: u64| {
            let mut req_opts = opts.clone();
            req_opts.timeout_ms = timeout_ms;
            async move {
                let res = fetch_http_manual_redirects(&url, &req_opts).await?;
                Ok::<Option<Value>, NetError>(serde_json::from_slice::<Value>(&res.bytes).ok())
            }
        };

        // Step 1: extensions=all
        let all_url = format!(
            "{base}/v3/weather/weatherInfo?key={amap_k}&city={encoded_city}&extensions=all"
        );
        match fetch_json(all_url, 10_000).await {
            Err(NetError::Cancelled) => return Err(NetError::Cancelled),
            Ok(Some(data)) => {
                if data["status"].as_str() == Some("1")
                    && let Some(first) = data["forecasts"].as_array().and_then(|a| a.first())
                {
                    if let Some(rendered) = format_amap_forecasts(first) {
                        return Ok(rendered);
                    }
                    // Empty forecast casts -> fallback to base
                    let base_url = format!(
                        "{base}/v3/weather/weatherInfo?key={amap_k}&city={encoded_city}&extensions=base"
                    );
                    if let Some(bdata) = fetch_json(base_url, 10_000).await?
                        && bdata["status"].as_str() == Some("1")
                        && let Some(live) = bdata["lives"].as_array().and_then(|a| a.first())
                    {
                        return Ok(format_amap_live(live));
                    }
                }

                // Step 2: Geocode -> adcode -> extensions=all
                let geo_url =
                    format!("{base}/v3/geocode/geo?key={amap_k}&address={encoded_city}");
                if let Ok(Some(gdata)) = fetch_json(geo_url, 5_000).await
                    && gdata["status"].as_str() == Some("1")
                    && let Some(adcode) = gdata["geocodes"]
                        .as_array()
                        .and_then(|a| a.first())
                        .and_then(|g| g["adcode"].as_str())
                        .filter(|s| !s.is_empty())
                {
                    let enc_ad: String =
                        url::form_urlencoded::byte_serialize(adcode.as_bytes()).collect();
                    let retry_url = format!(
                        "{base}/v3/weather/weatherInfo?key={amap_k}&city={enc_ad}&extensions=all"
                    );
                    if let Ok(Some(rdata)) = fetch_json(retry_url, 10_000).await
                        && rdata["status"].as_str() == Some("1")
                        && let Some(first) = rdata["forecasts"].as_array().and_then(|a| a.first())
                        && let Some(rendered) = format_amap_forecasts(first)
                    {
                        return Ok(rendered);
                    }
                }

                // Step 3: extensions=base live weather
                let base_url = format!(
                    "{base}/v3/weather/weatherInfo?key={amap_k}&city={encoded_city}&extensions=base"
                );
                match fetch_json(base_url, 10_000).await {
                    Err(NetError::Cancelled) => return Err(NetError::Cancelled),
                    Ok(Some(bdata))
                        if bdata["status"].as_str() == Some("1")
                            && bdata["lives"].as_array().is_some_and(|a| !a.is_empty()) =>
                    {
                        return Ok(format_amap_live(&bdata["lives"][0]));
                    }
                    _ => {}
                }
            }
            Ok(None) | Err(_) => {}
        }
    }

    if let Some(owm_k) = owm {
        return query_openweathermap(city_name, owm_k, owm_base_override, allow_private, cancel)
            .await;
    }

    Ok(format!(
        "\n\n【天气查询失败】未能查询到 \"{city_name}\" 的天气信息，所有数据源均不可用。\n"
    ))
}
