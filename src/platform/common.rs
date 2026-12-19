//! 3-OS(macOS · Linux · Windows 11) 플랫폼 백엔드가 공유하는 순수 파싱·검증 로직.
//! 모든 OS에서 항상 컴파일되고 단위 테스트로 검증된다.
#![allow(dead_code)]
use serde::Serialize;
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const MIB: u64 = 1 << 20;
pub const GIB: u64 = 1 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuVendor {
    Apple,
    Nvidia,
    Amd,
    Intel,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryTopology {
    Unified,
    Discrete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GpuDevice {
    pub name: String,
    pub vendor: GpuVendor,
    pub vram_total_bytes: u64,
    pub vram_free_bytes: Option<u64>,
    pub dedicated_carveout_bytes: Option<u64>,
    pub topology: MemoryTopology,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HardwareProfile {
    pub cpu_brand: String,
    pub physical_cores: u32,
    pub logical_cores: u32,
    pub ram_total_bytes: u64,
    pub ram_available_bytes: Option<u64>,
    pub pagefile_bytes: Option<u64>,
    pub gpus: Vec<GpuDevice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalTierRecommendation {
    pub label: String,
    pub summary: String,
    pub max_context_tokens: u64,
    pub effective_budget_bytes: u64,
    pub advisories: Vec<String>,
}

/// 사람이 읽을 메모리 크기. PC 사양표처럼 1024 단위를 GB로 적는다.
pub fn format_bytes_gib(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{}GB", format!("{:.1}", bytes as f64 / GIB as f64).trim_end_matches(".0"))
    } else {
        format!("{}MB", bytes / MIB)
    }
}

pub fn describe_gpu(g: &GpuDevice) -> String {
    let memory = match g.topology {
        MemoryTopology::Discrete => format!("전용 메모리 {}", format_bytes_gib(g.vram_total_bytes)),
        // 내장 그래픽은 쓸 수 있는 양을 알려 주지 않기도 한다.
        MemoryTopology::Unified if g.vram_total_bytes == 0 => "시스템 메모리 공유".into(),
        MemoryTopology::Unified => format!("시스템 메모리 공유, 최대 {}", format_bytes_gib(g.vram_total_bytes)),
    };
    format!("{} ({memory})", g.name)
}

fn parse_meminfo_kb(line: &str) -> Option<u64> {
    let (_, rest) = line.split_once(':')?;
    let kb = rest.split_ascii_whitespace().next()?.parse::<u64>().ok()?;
    Some(kb.saturating_mul(1024))
}

/// Linux `/proc/meminfo`에서 `(총 RAM, 가용 RAM)`을 바이트 단위로 추출한다.
pub fn parse_linux_meminfo(content: &str) -> (u64, Option<u64>) {
    let (mut total, mut avail, mut free, mut buffers, mut cached) = (0u64, None, 0u64, 0u64, 0u64);
    for line in content.lines() {
        if line.starts_with("MemTotal:") {
            total = parse_meminfo_kb(line).unwrap_or(0);
        } else if line.starts_with("MemAvailable:") {
            avail = parse_meminfo_kb(line);
        } else if line.starts_with("MemFree:") {
            free = parse_meminfo_kb(line).unwrap_or(0);
        } else if line.starts_with("Buffers:") {
            buffers = parse_meminfo_kb(line).unwrap_or(0);
        } else if line.starts_with("Cached:") {
            cached = parse_meminfo_kb(line).unwrap_or(0);
        }
    }
    let fallback_sum = free.saturating_add(buffers).saturating_add(cached);
    let fallback_avail = (fallback_sum > 0).then_some(fallback_sum);
    (total, avail.or(fallback_avail).map(|a| if total > 0 { a.min(total) } else { a }))
}

fn parse_finite_cgroup_limit(text: Option<&str>, max_sane: u64) -> Option<u64> {
    let t = text?.trim();
    if t.is_empty() || t == "max" {
        return None;
    }
    let val = t.parse::<u64>().ok()?;
    (val > 0 && val < max_sane).then_some(val)
}

fn parse_kv_bytes(text: Option<&str>, keys: &[&str]) -> u64 {
    let Some(t) = text else { return 0 };
    for key in keys {
        for line in t.lines() {
            let mut it = line.split_ascii_whitespace();
            if let (Some(k), Some(v)) = (it.next(), it.next())
                && k == *key
                && let Ok(bytes) = v.parse::<u64>()
            {
                return bytes;
            }
        }
    }
    0
}

/// Linux `/proc/self/cgroup`에서 `(v2_subpath, v1_memory_subpath)` 상대 경로를 추출한다.
/// 루트(`/`)이거나 `..`·`.`·제어문자가 포함된 경로는 안전을 위해 `None`으로 건너뛴다.
pub fn parse_proc_self_cgroup(content: &str) -> (Option<String>, Option<String>) {
    let clean_subpath = |raw: &str| -> Option<String> {
        let trimmed = raw.trim().trim_matches('/');
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return None;
        }
        if trimmed.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
            return None;
        }
        Some(trimmed.to_string())
    };
    let mut v2 = None;
    let mut v1_mem = None;
    for line in content.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(hier), Some(ctrls), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if hier == "0" && ctrls.is_empty() && v2.is_none() {
            v2 = clean_subpath(path);
        } else if ctrls.split(',').any(|c| c == "memory") && v1_mem.is_none() {
            v1_mem = clean_subpath(path);
        }
    }
    (v2, v1_mem)
}

/// Linux cgroup v2(`memory.max`/`memory.high`/`memory.current`/`memory.stat`) 또는
/// cgroup v1(`memory.limit_in_bytes`/`memory.usage_in_bytes`/`memory.stat`) 메모리 상한을 파싱한다.
pub fn parse_cgroup_memory_limit(
    v2_max: Option<&str>,
    v2_high: Option<&str>,
    v2_current: Option<&str>,
    v2_stat: Option<&str>,
    v1_limit: Option<&str>,
    v1_usage: Option<&str>,
    v1_stat: Option<&str>,
) -> (Option<u64>, Option<u64>) {
    let max_v2 = parse_finite_cgroup_limit(v2_max, 1u64 << 60);
    let high_v2 = parse_finite_cgroup_limit(v2_high, 1u64 << 60);
    let v2_cap = match (max_v2, high_v2) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if let Some(limit) = v2_cap {
        let avail = parse_finite_cgroup_limit(v2_current, 1u64 << 60).map(|cur| {
            let clean_cache = parse_kv_bytes(v2_stat, &["inactive_file", "file"]);
            limit.saturating_sub(cur.saturating_sub(clean_cache))
        });
        return (Some(limit), avail);
    }
    if let Some(limit) = parse_finite_cgroup_limit(v1_limit, 1u64 << 50) {
        let avail = parse_finite_cgroup_limit(v1_usage, 1u64 << 50).map(|usage| {
            let clean_cache = parse_kv_bytes(v1_stat, &["total_inactive_file", "inactive_file", "cache"]);
            limit.saturating_sub(usage.saturating_sub(clean_cache))
        });
        return (Some(limit), avail);
    }
    (None, None)
}

/// 호스트 RAM을 컨테이너 cgroup 메모리 상한으로 클램프한다.
pub fn apply_cgroup_memory_clamp(host_total: u64, host_avail: Option<u64>, cgroup_limit: Option<u64>, cgroup_avail: Option<u64>) -> (u64, Option<u64>) {
    let total = match cgroup_limit {
        Some(lim) if lim > 0 && (host_total == 0 || lim < host_total) => lim,
        _ => host_total,
    };
    let avail = match (host_avail, cgroup_avail) {
        (Some(h), Some(c)) => Some(h.min(c)),
        (Some(h), None) => Some(h),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    }
    .map(|a| if total > 0 { a.min(total) } else { a });
    (total, avail)
}

/// Linux `/proc/cpuinfo`에서 `(브랜드명, 물리 코어 수, 논리 스레드 수)`를 추출한다.
pub fn parse_linux_cpuinfo(content: &str) -> (String, u32, u32) {
    let mut brand = String::new();
    let mut logical = 0u32;
    let mut cur_phys: Option<u32> = None;
    let mut cur_core: Option<u32> = None;
    let mut cur_cpu_cores: Option<u32> = None;
    let mut distinct_cores: HashSet<(u32, u32)> = HashSet::new();
    let mut cores_by_pkg: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();

    let flush =
        |phys: &mut Option<u32>, core: &mut Option<u32>, cpu_cores: &mut Option<u32>, distinct: &mut HashSet<(u32, u32)>, pkgs: &mut std::collections::HashMap<u32, u32>| {
            if let Some(p) = *phys {
                if let Some(c) = *core {
                    distinct.insert((p, c));
                }
                if let Some(cc) = *cpu_cores {
                    pkgs.entry(p).or_insert(cc);
                }
            }
            *phys = None;
            *core = None;
            *cpu_cores = None;
        };

    for line in content.lines() {
        if line.trim().is_empty() {
            flush(&mut cur_phys, &mut cur_core, &mut cur_cpu_cores, &mut distinct_cores, &mut cores_by_pkg);
            continue;
        }
        let Some((k, v)) = line.split_once(':') else { continue };
        let key = k.trim();
        let val = v.trim();
        match key {
            "processor" => {
                if cur_phys.is_some() || cur_core.is_some() || cur_cpu_cores.is_some() {
                    flush(&mut cur_phys, &mut cur_core, &mut cur_cpu_cores, &mut distinct_cores, &mut cores_by_pkg);
                }
                logical += 1;
            }
            "model name" | "Hardware" | "Processor" | "cpu model" if brand.is_empty() && !val.is_empty() => {
                brand = val.to_string();
            }
            "physical id" => cur_phys = val.parse().ok(),
            "core id" => cur_core = val.parse().ok(),
            "cpu cores" => cur_cpu_cores = val.parse().ok(),
            _ => {}
        }
    }
    flush(&mut cur_phys, &mut cur_core, &mut cur_cpu_cores, &mut distinct_cores, &mut cores_by_pkg);

    let physical = if !distinct_cores.is_empty() {
        distinct_cores.len() as u32
    } else if !cores_by_pkg.is_empty() {
        cores_by_pkg.values().copied().sum::<u32>()
    } else {
        logical
    };
    (brand, physical.max(1), logical.max(physical).max(1))
}

/// AMD KFD `/sys/class/kfd/kfd/topology/nodes/<N>/properties`에서
/// `(cpu_cores_count, simd_count, drm_render_minor)`를 파싱한다.
pub fn parse_kfd_node_properties(content: &str) -> (u32, u32, u32) {
    let (mut cpu_cores, mut simd_count, mut render_minor) = (0u32, 0u32, 0u32);
    for line in content.lines() {
        let mut it = line.split_ascii_whitespace();
        let (Some(k), Some(v)) = (it.next(), it.next()) else { continue };
        let Ok(n) = v.parse::<u32>() else { continue };
        match k {
            "cpu_cores_count" => cpu_cores = n,
            "simd_count" => simd_count = n,
            "drm_render_minor" => render_minor = n,
            _ => {}
        }
    }
    (cpu_cores, simd_count, render_minor)
}

/// Linux AMD DRM sysfs(`mem_info_vram_total`, `mem_info_vram_used`, `mem_info_gtt_total`)를 해석한다.
/// APU는 `MemoryTopology::Unified`와 `dedicated_carveout_bytes`로 표시해 실효 RAM 이중 계산을 막는다.
pub fn parse_amd_drm_gpu(
    name: &str,
    vram_total_text: Option<&str>,
    vram_used_text: Option<&str>,
    gtt_total_text: Option<&str>,
    is_apu_hint: bool,
    _host_ram_total: u64,
) -> Option<GpuDevice> {
    let parse_u64 = |s: Option<&str>| s.and_then(|t| t.trim().parse::<u64>().ok());
    let vram_total = parse_u64(vram_total_text).unwrap_or(0);
    let vram_used = parse_u64(vram_used_text);
    let gtt_total = parse_u64(gtt_total_text).unwrap_or(0);
    if vram_total == 0 && gtt_total == 0 {
        return None;
    }
    let clean_name = if name.trim().is_empty() { "AMD GPU" } else { name.trim() }.to_string();
    if is_apu_hint {
        let effective_pool = gtt_total.max(vram_total);
        return Some(GpuDevice {
            name: clean_name,
            vendor: GpuVendor::Amd,
            vram_total_bytes: effective_pool,
            vram_free_bytes: None,
            dedicated_carveout_bytes: (vram_total > 0).then_some(vram_total),
            topology: MemoryTopology::Unified,
        });
    }
    Some(GpuDevice {
        name: clean_name,
        vendor: GpuVendor::Amd,
        vram_total_bytes: vram_total,
        vram_free_bytes: vram_used.map(|u| vram_total.saturating_sub(u)),
        dedicated_carveout_bytes: None,
        topology: MemoryTopology::Discrete,
    })
}

/// `nvidia-smi --query-gpu=name,memory.total,memory.free --format=csv,noheader,nounits` 출력을 파싱한다.
pub fn parse_nvidia_smi_csv(stdout: &str) -> Vec<GpuDevice> {
    let mut out = Vec::new();
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let cols: Vec<&str> = line.split(',').map(str::trim).collect();
        if cols.len() < 3 {
            continue;
        }
        let Ok(total_mib) = cols[1].parse::<u64>() else { continue };
        let free_mib = cols[2].parse::<u64>().ok();
        out.push(GpuDevice {
            name: cols[0].to_string(),
            vendor: GpuVendor::Nvidia,
            vram_total_bytes: total_mib.saturating_mul(MIB),
            vram_free_bytes: free_mib.map(|m| m.saturating_mul(MIB)),
            dedicated_carveout_bytes: None,
            topology: MemoryTopology::Discrete,
        });
    }
    out
}

fn parse_size_label_bytes(label: &str) -> Option<u64> {
    let mut it = label.split_ascii_whitespace();
    let num = it.next()?.parse::<f64>().ok()?;
    let unit = it.next()?.to_ascii_lowercase();
    let mult = match unit.as_str() {
        "tb" | "tib" => (GIB as f64) * 1024.0,
        "gb" | "gib" => GIB as f64,
        "mb" | "mib" => MIB as f64,
        "kb" | "kib" => 1024.0,
        "b" | "bytes" => 1.0,
        _ => return None,
    };
    let prod = num * mult;
    (num.is_finite() && num > 0.0 && prod.is_finite()).then_some(prod as u64)
}

fn detect_gpu_vendor(text: &str) -> GpuVendor {
    let low = text.to_ascii_lowercase();
    if low.contains("apple") {
        GpuVendor::Apple
    } else if low.contains("nvidia") || low.contains("ven_10de") {
        GpuVendor::Nvidia
    } else if low.contains("amd") || low.contains("ati") || low.contains("radeon") || low.contains("ven_1002") {
        GpuVendor::Amd
    } else if low.contains("intel") || low.contains("ven_8086") {
        GpuVendor::Intel
    } else {
        GpuVendor::Unknown
    }
}

/// macOS `/usr/sbin/system_profiler SPDisplaysDataType -json` 출력을 파싱한다.
pub fn parse_macos_sp_displays_json(json_text: &str) -> Vec<GpuDevice> {
    let Ok(val) = serde_json::from_str::<Value>(json_text) else { return Vec::new() };
    let Some(items) = val["SPDisplaysDataType"].as_array() else { return Vec::new() };
    let mut out = Vec::new();
    for item in items {
        let name = item["sppci_model"].as_str().or_else(|| item["_name"].as_str()).unwrap_or("GPU").trim().to_string();
        let vendor_hint = item["spdisplays_vendor"].as_str().unwrap_or("");
        let vendor = detect_gpu_vendor(&format!("{vendor_hint} {name}"));
        let discrete_vram = item["spdisplays_vram"].as_str().and_then(parse_size_label_bytes);
        let shared_vram = item["spdisplays_vram_shared"].as_str().and_then(parse_size_label_bytes);
        let (vram_total_bytes, topology) = if vendor == GpuVendor::Apple {
            (shared_vram.or(discrete_vram).unwrap_or(0), MemoryTopology::Unified)
        } else if let Some(d) = discrete_vram {
            (d, MemoryTopology::Discrete)
        } else if let Some(s) = shared_vram {
            (s, MemoryTopology::Unified)
        } else {
            continue;
        };
        out.push(GpuDevice { name, vendor, vram_total_bytes, vram_free_bytes: None, dedicated_carveout_bytes: None, topology });
    }
    out
}

/// Windows Registry `HardwareInformation.qwMemorySize` 바이트 배열을 64-bit VRAM 용량으로 디코딩한다.
/// 4 GiB 초과 GPU를 정확히 보존하기 위해 8바이트 리틀엔디언(`u64::from_le_bytes`)을 우선 사용한다.
pub fn decode_reg_vram_qword(bytes: &[u8]) -> Option<u64> {
    if bytes.len() == 8 {
        let val = u64::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]]);
        return (val > 0).then_some(val);
    }
    if bytes.len() == 4 {
        let val = u64::from(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
        return (val > 0).then_some(val);
    }
    None
}

/// Windows Registry `HardwareInformation.qwMemorySize`로 읽은 GPU를 외장/통합 토폴로지로 분류한다.
/// Intel UHD/Iris Xe 등 내장 GPU나 소용량 AMD APU는 DVMT/카브아웃(128 MiB~2 GiB)을 보고하므로
/// (이름이 분명한 AMD 내장 GPU는 메인보드 설정에 따라 그보다 크게 떼어 두기도 해 크기를 보지 않는다)
/// `MemoryTopology::Unified`로 분류해 `recommend_local_tier`가 시스템 RAM 기준 예산을 사용하게 한다.
pub fn classify_windows_reg_gpu(name: &str, vendor: GpuVendor, vram_bytes: u64) -> GpuDevice {
    let low = name.to_ascii_lowercase();
    let is_intel_igpu = vendor == GpuVendor::Intel && vram_bytes <= 2 * GIB && (!low.contains("arc") || vram_bytes < GIB);
    // 낱말째로 본다. 오래된 외장 카드 `HD 8740M`의 이름에도 `740m`이 들어 있다.
    let known_amd_igpu = low.contains("radeon graphics")
        || low.contains("radeon(tm) graphics")
        || low.split_whitespace().any(|w| matches!(w, "610m" | "660m" | "680m" | "740m" | "760m" | "780m" | "840m" | "860m" | "880m" | "890m" | "8050s" | "8060s"));
    let is_amd_apu =
        vendor == GpuVendor::Amd && (known_amd_igpu || vram_bytes <= GIB || (vram_bytes <= 2 * GIB && (low.contains("vega") || low.contains("integrated") || low.contains("apu"))));
    let clean_name = name.trim().to_string();
    if is_intel_igpu || is_amd_apu {
        GpuDevice {
            name: clean_name,
            vendor,
            vram_total_bytes: 0,
            vram_free_bytes: None,
            dedicated_carveout_bytes: (vram_bytes > 0).then_some(vram_bytes),
            topology: MemoryTopology::Unified,
        }
    } else {
        GpuDevice { name: clean_name, vendor, vram_total_bytes: vram_bytes, vram_free_bytes: None, dedicated_carveout_bytes: None, topology: MemoryTopology::Discrete }
    }
}

struct LocalModel {
    size: &'static str,
    quant: &'static str,
    context_k: u64,
    weights_mib: u64,
    kv_kib_per_token: u64,
}

impl LocalModel {
    /// 파일 + 컨텍스트 메모리 + 계산용 여유 512 MiB. 토큰당 KiB × 1024토큰(1K) = MiB라서 그대로 곱한다.
    fn need_bytes(&self) -> u64 {
        (self.weights_mib + self.context_k * self.kv_kib_per_token + 512) * MIB
    }
}

/// 필요한 메모리가 작은 것부터. 들어가는 것 가운데 마지막을 권한다.
///
/// 파일 크기 = 매개변수 수 × 매개변수당 비트(Q4_K_M 약 4.9, Q6_K 약 6.6) ÷ 8.
/// 컨텍스트 메모리(16비트) = 2(K·V) × 층 × KV 헤드 × 128 × 2바이트. 층과 헤드는 Qwen3와 Llama 3.3의 공개 구조를 따랐다.
///
/// | 모델 | 파일 | 층 × KV 헤드 | 토큰당 | 컨텍스트 | 합계(여유 포함) |
/// |---|---|---|---|---|---|
/// | 4B Q4 | 2.3 GiB | 36 × 8 | 144 KiB | 8K = 1.1 GiB | 4.0 GiB |
/// | 8B Q4 | 4.7 | 36 × 8 | 144 | 16K = 2.3 | 7.4 |
/// | 8B Q4 | 4.7 | 36 × 8 | 144 | 32K = 4.5 | 9.7 |
/// | 14B Q4 | 8.4 | 40 × 8 | 160 | 32K = 5.0 | 13.9 |
/// | 30B-A3B Q4 | 17.3 | 48 × 4 | 96 | 32K = 3.0 | 20.8 |
/// | 32B Q4 | 18.4 | 64 × 8 | 256 | 32K = 8.0 | 26.9 |
/// | 32B Q6 | 25.0 | 64 × 8 | 256 | 64K = 16.0 | 41.5 |
/// | 70B Q4 | 39.6 | 80 × 8 | 320 | 64K = 20.0 | 60.1 |
const LOCAL_MODELS: &[LocalModel] = &[
    LocalModel { size: "4B", quant: "Q4_K_M", context_k: 8, weights_mib: 2_384, kv_kib_per_token: 144 },
    LocalModel { size: "8B", quant: "Q4_K_M", context_k: 16, weights_mib: 4_797, kv_kib_per_token: 144 },
    LocalModel { size: "8B", quant: "Q4_K_M", context_k: 32, weights_mib: 4_797, kv_kib_per_token: 144 },
    LocalModel { size: "14B", quant: "Q4_K_M", context_k: 32, weights_mib: 8_583, kv_kib_per_token: 160 },
    LocalModel { size: "30B-A3B", quant: "Q4_K_M", context_k: 32, weights_mib: 17_700, kv_kib_per_token: 96 },
    LocalModel { size: "32B", quant: "Q4_K_M", context_k: 32, weights_mib: 18_845, kv_kib_per_token: 256 },
    LocalModel { size: "32B", quant: "Q6_K", context_k: 64, weights_mib: 25_635, kv_kib_per_token: 256 },
    LocalModel { size: "70B", quant: "Q4_K_M", context_k: 64, weights_mib: 40_550, kv_kib_per_token: 320 },
];

/// 전용 카드도 Apple 칩도 아닌 PC에 권하는 가장 큰 파일. 답 한 토큰마다 모델 전체를 메모리에서 읽으므로,
/// 메모리를 초당 80GB쯤 읽는 보통 PC에서 32B(18.4 GiB)는 초당 4토큰이 한계다. 30B-A3B는 일부만 읽어 훨씬 빠르다.
const SLOW_PC_MAX_WEIGHTS_MIB: u64 = 18_000;

/// 그래픽 카드 메모리에서 화면 표시 몫을 뺀 양.
fn card_budget(g: &GpuDevice) -> u64 {
    g.vram_total_bytes.saturating_sub((g.vram_total_bytes / 20).min(1536 * MIB))
}

/// 하드웨어 프로파일을 바탕으로 로컬 모델/양자화/컨텍스트 권장 등급을 계산한다.
/// `summary`는 프로그래머가 아닌 사람에게 그대로 보여 줄 수 있는 문장이다.
///
/// macOS의 GPU 몫은 램의 75%로 잡는다. 램 64 GiB인 M5 Pro에서 Metal이 알려 준 한도는 51.8 GiB(81%)여서 75%(48 GiB)가 안전한 쪽이고,
/// 이 크기에서는 운영체제와 다른 앱 몫 30%를 뺀 44.8 GiB가 먼저 걸린다.
pub fn recommend_local_tier(hw: &HardwareProfile) -> LocalTierRecommendation {
    let mut advisories = Vec::new();
    let ram = hw.ram_total_bytes;

    // 가장 작은 모델도 들어가지 않는 카드는 없는 것으로 친다. 카드가 있다고 카드 없는 PC보다 못한 안내를 하지 않는다.
    let discrete_gpus: Vec<&GpuDevice> = hw.gpus.iter().filter(|g| g.topology == MemoryTopology::Discrete && card_budget(g) >= LOCAL_MODELS[0].need_bytes()).collect();
    let unified_gpu = hw.gpus.iter().find(|g| g.topology == MemoryTopology::Unified);

    let slow = discrete_gpus.is_empty() && unified_gpu.is_none_or(|g| g.vendor != GpuVendor::Apple);

    let effective_budget_bytes = if let Some(primary) = discrete_gpus.iter().copied().max_by_key(|g| g.vram_total_bytes) {
        let budget = card_budget(primary);
        if discrete_gpus.len() > 1 {
            advisories.push(format!("그래픽 카드가 {}개 있어 메모리가 가장 큰 카드({})를 기준으로 계산했습니다.", discrete_gpus.len(), primary.name));
        }
        let ram_headroom = hw.ram_available_bytes.unwrap_or(ram);
        if ram_headroom >= 16 * GIB && budget < 32 * GIB {
            advisories.push(format!("시스템 메모리가 {} 남아 있어, 그래픽 카드에 다 들어가지 않는 더 큰 모델도 느리게는 돌릴 수 있습니다.", format_bytes_gib(ram_headroom)));
        }
        budget
    } else if let Some(ugpu) = unified_gpu {
        let reserve = if ram >= 64 * GIB { ram.saturating_mul(3) / 10 } else { (ram.saturating_mul(15) / 100).max(7 * GIB) };
        let mut budget = ram.saturating_sub(reserve);
        if ugpu.vendor == GpuVendor::Apple {
            let apple_cap = ram.saturating_mul(3) / 4;
            budget = budget.min(apple_cap);
            if ugpu.vram_total_bytes > 0 && ugpu.vram_total_bytes < budget {
                budget = ugpu.vram_total_bytes;
            }
        }
        if let Some(carve) = ugpu.dedicated_carveout_bytes
            && carve > 0
        {
            advisories.push(format!("그래픽용으로 떼어 둔 메모리({})는 이중으로 세지 않았습니다.", format_bytes_gib(carve)));
        }
        if ram <= 8 * GIB {
            advisories.push("메모리가 8GB 이하라 운영체제가 쓰고 나면 로컬 모델에 남는 메모리가 매우 적습니다.".into());
        }
        budget
    } else {
        let reserve = if ram >= 64 * GIB { ram.saturating_mul(3) / 10 } else { (ram.saturating_mul(15) / 100).max(7 * GIB) };
        advisories.push("로컬 모델에 쓸 만한 그래픽 장치를 찾지 못해 CPU만 쓰는 것으로 계산했습니다.".into());
        ram.saturating_sub(reserve)
    };

    if let Some(pf) = hw.pagefile_bytes
        && pf < 4 * GIB
    {
        advisories
            .push(format!("Windows 페이지파일(메모리가 모자랄 때 쓰는 디스크 공간)이 {}로 작습니다. 큰 모델을 열다 멈추지 않도록 4GB 이상으로 늘리세요.", format_bytes_gib(pf)));
    }

    let budget = format_bytes_gib(effective_budget_bytes);
    let (label, summary, max_context_tokens) = match LOCAL_MODELS.iter().rfind(|m| m.need_bytes() <= effective_budget_bytes && !(slow && m.weights_mib > SLOW_PC_MAX_WEIGHTS_MIB)) {
        None if ram == 0 && discrete_gpus.is_empty() => ("확인 못 함".into(), "이 PC의 메모리 크기를 알아내지 못해 맞는 로컬 모델을 고르지 못했습니다.".into(), 0),
        None => ("권장 안 함".into(), format!("이 PC는 모델에 쓸 수 있는 메모리가 약 {budget}뿐이라 로컬 모델로 코딩하는 것을 권하지 않습니다."), 0),
        Some(m) => {
            let LocalModel { size, quant, context_k, .. } = m;
            let mut text = format!(
                "이 PC에는 {size} 크기까지의 로컬 모델이 맞습니다. 모델을 받을 때 이름에 {size}와 {quant} 표시가 있는 것을 고르고, 한 번에 기억하는 길이(컨텍스트)는 {},{:03}토큰으로 맞추세요. 모델에 쓸 수 있는 메모리 약 {budget} 중 약 {}를 씁니다.",
                context_k * 1024 / 1000,
                context_k * 1024 % 1000,
                format_bytes_gib(m.need_bytes())
            );
            if *context_k < 16 {
                text.push_str(" 이 크기는 간단한 질문에는 쓸 만하지만 코드를 고치는 일에는 모자랍니다.");
            }
            if slow {
                text.push_str(" 다만 로컬 모델에 알맞은 그래픽 카드가 없어 답이 느립니다. 너무 오래 걸리면 더 작은 모델을 쓰세요.");
            }
            (format!("{size} {quant} @ {context_k}K"), text, context_k * 1024)
        }
    };

    LocalTierRecommendation { label, summary, max_context_tokens, effective_budget_bytes, advisories }
}

/// Linux `/proc/<pid>/stat`에서 프로세스 시작 시각(`starttime`, 필드 22 = `)` 뒤 20번째 토큰)을 추출한다.
/// 프로세스 이름(`comm`)에 공백이나 괄호가 포함돼도 마지막 `')'`를 기준으로 파싱해 안전하다.
pub fn parse_proc_stat_starttime(stat_content: &str) -> Option<u64> {
    parse_proc_stat_ppid_and_starttime(stat_content).map(|(_, st)| st)
}

/// Linux `/proc/<pid>/stat`에서 `(ppid, starttime)`을 추출한다.
pub fn parse_proc_stat_ppid_and_starttime(stat_content: &str) -> Option<(i32, u64)> {
    let rparen = stat_content.rfind(')')?;
    let after = stat_content.get(rparen + 1..)?.trim_start();
    // `)` 바로 다음 필드가 index 0 (`state`), index 1이 `ppid`, index 19가 `starttime`(전체 22번째 필드).
    let mut fields = after.split_ascii_whitespace();
    let _state = fields.next()?;
    let ppid = fields.next()?.parse::<i32>().ok()?;
    let starttime = fields.nth(17)?.parse::<u64>().ok()?;
    Some((ppid, starttime))
}

fn is_loopback_proc_hex(hex_ip: &str, is_v6: bool) -> bool {
    if !is_v6 {
        return hex_ip.eq_ignore_ascii_case("0100007F");
    }
    hex_ip.eq_ignore_ascii_case("00000000000000000000000001000000") || hex_ip.eq_ignore_ascii_case("0000000000000000FFFF00000100007F")
}

/// Linux `/proc/net/tcp` · `/proc/net/tcp6` 내용을 검사해 `port` 리스너가 모두 루프백이며
/// 이 격리 소켓 집합(`member_inodes`)에 속하는지 확인한다. `0.0.0.0` / `::` 또는 외부 PID는 즉시 거부한다.
pub fn check_proc_net_listeners(tcp4: &str, tcp6: &str, port: u16, member_inodes: &HashSet<u64>) -> bool {
    let mut found = false;
    for (table, is_v6) in [(tcp4, false), (tcp6, true)] {
        for line in table.lines().skip(1) {
            let cols: Vec<&str> = line.split_ascii_whitespace().collect();
            if cols.len() <= 9 {
                continue;
            }
            // state "0A" == TCP_LISTEN
            if !cols[3].eq_ignore_ascii_case("0A") {
                continue;
            }
            let Some((hex_ip, hex_port)) = cols[1].split_once(':') else { continue };
            let Ok(listen_port) = u16::from_str_radix(hex_port, 16) else { continue };
            if listen_port != port {
                continue;
            }
            if !is_loopback_proc_hex(hex_ip, is_v6) {
                return false;
            }
            let Ok(inode) = cols[9].parse::<u64>() else { return false };
            if inode == 0 || !member_inodes.contains(&inode) {
                return false;
            }
            found = true;
        }
    }
    found
}

/// Windows `GetExtendedTcpTable` 등에서 얻은 `(ip, port, owning_pid)` 목록을 검증한다.
pub fn check_ip_port_listeners(rows: &[(&str, u16, u32)], port: u16, member_pids: &[u32]) -> bool {
    let mut found = false;
    for &(ip, listen_port, pid) in rows {
        if listen_port != port {
            continue;
        }
        if ip != "127.0.0.1" && ip != "::1" {
            return false;
        }
        if pid == 0 || !member_pids.contains(&pid) {
            return false;
        }
        found = true;
    }
    found
}

/// Windows verbatim 경로(`\\?\C:\...`, `\\?\UNC\server\share\...`) 접두사를 표준 경로로 정규화한다.
pub fn strip_win_verbatim(p: &str) -> String {
    if let Some(unc) = p.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = p.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        p.to_string()
    }
}

fn is_win_or_posix_absolute(s: &str) -> bool {
    let b = s.as_bytes();
    Path::new(s).is_absolute() || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')) || s.starts_with(r"\\")
}

/// 현재 작업 디렉터리(CWD)를 절대 탐색하지 않고 신뢰된 절대 디렉터리 목록에서만 Windows 실행 파일을 찾는다.
pub fn resolve_safe_windows_binary(cmd: &str, search_dirs: &[PathBuf], pathext: &[&str]) -> Option<PathBuf> {
    if cmd.is_empty() || cmd.chars().any(char::is_control) {
        return None;
    }
    let has_sep = cmd.contains('/') || cmd.contains('\\');
    let has_ext = Path::new(cmd).file_name().and_then(|n| n.to_str()).is_some_and(|n| n.contains('.'));
    let exts: Vec<&str> = if has_ext { vec![""] } else { pathext.iter().copied().chain([""]).collect() };

    if is_win_or_posix_absolute(cmd) {
        for ext in &exts {
            let cand = PathBuf::from(format!("{cmd}{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
        return None;
    }
    // `.\evil.exe` 등 상대 경로 지정은 CWD 하이재킹 위험이므로 거부한다.
    if has_sep {
        return None;
    }
    for dir in search_dirs {
        let dir_str = dir.to_string_lossy();
        if !is_win_or_posix_absolute(&dir_str) {
            continue;
        }
        for ext in &exts {
            let cand = dir.join(format!("{cmd}{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempDir;
    use std::fs;

    #[test]
    fn parses_proc_stat_with_spaces_and_parens_in_comm() {
        let line = "4210 (my (weird) proc) S 100 4210 4210 0 -1 4194304 12 0 0 0 1 0 0 0 20 0 1 0 987654321 12345 10";
        assert_eq!(parse_proc_stat_ppid_and_starttime(line), Some((100, 987654321)));
        assert_eq!(parse_proc_stat_starttime(line), Some(987654321));
        assert_eq!(parse_proc_stat_starttime("malformed"), None);
    }

    #[test]
    fn proc_net_listeners_accepts_own_loopback_and_rejects_wildcard_or_foreign() {
        let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        let mine: HashSet<u64> = [55501, 55502].into_iter().collect();

        // 8080 = 0x1F90
        let ok4 = format!("{header}   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 55501 1 0 0 0 0 0\n");
        assert!(check_proc_net_listeners(&ok4, header, 8080, &mine));

        let ok6 = format!(
            "{header}   0: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 55502 1 0 0 0 0 0\n"
        );
        assert!(check_proc_net_listeners(header, &ok6, 8080, &mine));

        // 0.0.0.0:8080 거부
        let wild4 = format!("{header}   0: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 55501 1 0 0 0 0 0\n");
        assert!(!check_proc_net_listeners(&wild4, header, 8080, &mine));

        // :::8080 거부
        let wild6 = format!(
            "{header}   0: 00000000000000000000000000000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 55502 1 0 0 0 0 0\n"
        );
        assert!(!check_proc_net_listeners(header, &wild6, 8080, &mine));

        // 외부 inode 거부
        let foreign = format!("{header}   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 99999 1 0 0 0 0 0\n");
        assert!(!check_proc_net_listeners(&foreign, header, 8080, &mine));

        // 일치 포트 없음 거부
        assert!(!check_proc_net_listeners(&ok4, header, 9090, &mine));
    }

    #[test]
    fn windows_ip_port_listeners_and_verbatim_paths() {
        assert!(check_ip_port_listeners(&[("127.0.0.1", 8080, 101), ("::1", 8080, 102)], 8080, &[101, 102]));
        assert!(!check_ip_port_listeners(&[("0.0.0.0", 8080, 101)], 8080, &[101]));
        assert!(!check_ip_port_listeners(&[("::", 8080, 101)], 8080, &[101]));
        assert!(!check_ip_port_listeners(&[("127.0.0.1", 8080, 999)], 8080, &[101]));
        assert!(!check_ip_port_listeners(&[], 8080, &[101]));

        assert_eq!(strip_win_verbatim(r"\\?\C:\Users\dev\repo"), r"C:\Users\dev\repo");
        assert_eq!(strip_win_verbatim(r"\\?\UNC\srv\share\sub"), r"\\srv\share\sub");
        assert_eq!(strip_win_verbatim(r"C:\plain\path"), r"C:\plain\path");
    }

    #[test]
    fn resolve_safe_windows_binary_blocks_cwd_hijack() {
        let d = TempDir::new("win-bin");
        let trusted = d.join("trusted");
        let rel_dir = PathBuf::from(".");
        fs::create_dir_all(&trusted).unwrap();
        fs::write(trusted.join("git.exe"), b"ok").unwrap();

        // 상대 디렉터리(`.`)만 있으면 찾지 못하고, 절대 디렉터리에서만 `.exe`를 찾는다.
        assert_eq!(resolve_safe_windows_binary("git", std::slice::from_ref(&rel_dir), &[".exe", ".cmd"]), None);
        assert_eq!(resolve_safe_windows_binary(r".\git.exe", std::slice::from_ref(&trusted), &[".exe"]), None);
        assert_eq!(resolve_safe_windows_binary("git", &[rel_dir, trusted.clone()], &[".exe", ".cmd"]), Some(trusted.join("git.exe")));
        assert_eq!(resolve_safe_windows_binary(trusted.join("git.exe").to_str().unwrap(), &[], &[".exe"]), Some(trusted.join("git.exe")));
    }

    #[test]
    fn parse_linux_meminfo_and_cgroup_clamp() {
        let meminfo = "\
MemTotal:       67108864 kB
MemFree:        10485760 kB
MemAvailable:   41943040 kB
Buffers:          524288 kB
Cached:          8388608 kB
";
        let (host_total, host_avail) = parse_linux_meminfo(meminfo);
        assert_eq!(host_total, 64 * GIB);
        assert_eq!(host_avail, Some(40 * GIB));

        // cgroup v2 8 GiB limit clamps 64 GiB host; clean file cache (2 GiB) is subtracted from current (5 GiB).
        let (cg_lim, cg_avail) = parse_cgroup_memory_limit(
            Some(&format!("{}\n", 8 * GIB)),
            Some("max\n"),
            Some(&format!("{}\n", 5 * GIB)),
            Some(&format!("anon {}\ninactive_file {}\n", 3 * GIB, 2 * GIB)),
            None,
            None,
            None,
        );
        assert_eq!(cg_lim, Some(8 * GIB));
        assert_eq!(cg_avail, Some(5 * GIB));
        let (clamped_total, clamped_avail) = apply_cgroup_memory_clamp(host_total, host_avail, cg_lim, cg_avail);
        assert_eq!(clamped_total, 8 * GIB);
        assert_eq!(clamped_avail, Some(5 * GIB));

        // cgroup v1 finite limit clamps when v2 is absent/unlimited.
        let (v1_lim, v1_avail) = parse_cgroup_memory_limit(
            Some("max\n"),
            Some("max\n"),
            None,
            None,
            Some(&format!("{}\n", 12 * GIB)),
            Some(&format!("{}\n", 6 * GIB)),
            Some(&format!("total_inactive_file {}\n", 2 * GIB)),
        );
        assert_eq!(v1_lim, Some(12 * GIB));
        assert_eq!(v1_avail, Some(8 * GIB));

        // Linux /proc/cpuinfo parser counts distinct physical/core pairs and logical processors.
        let cpuinfo = "\
processor\t: 0
model name\t: AMD Ryzen AI Max+ 395
physical id\t: 0
core id\t\t: 0
cpu cores\t: 2
processor\t: 1
model name\t: AMD Ryzen AI Max+ 395
physical id\t: 0
core id\t\t: 0
cpu cores\t: 2
processor\t: 2
model name\t: AMD Ryzen AI Max+ 395
physical id\t: 0
core id\t\t: 1
cpu cores\t: 2
processor\t: 3
model name\t: AMD Ryzen AI Max+ 395
physical id\t: 0
core id\t\t: 1
cpu cores\t: 2
";
        let (brand, phys, log) = parse_linux_cpuinfo(cpuinfo);
        assert_eq!(brand, "AMD Ryzen AI Max+ 395");
        assert_eq!((phys, log), (2, 4));
    }

    #[test]
    fn parse_linux_amd_sysfs_apu_dedup() {
        let kfd_props = "cpu_cores_count 16\nsimd_count 80\ndrm_render_minor 128\n";
        assert_eq!(parse_kfd_node_properties(kfd_props), (16, 80, 128));

        let apu =
            parse_amd_drm_gpu("AMD Radeon 8060S Graphics", Some(&format!("{}\n", 4 * GIB)), Some(&format!("{}\n", GIB)), Some(&format!("{}\n", 32 * GIB)), true, 64 * GIB).unwrap();
        assert_eq!(apu.vendor, GpuVendor::Amd);
        assert_eq!(apu.topology, MemoryTopology::Unified);
        assert_eq!(apu.dedicated_carveout_bytes, Some(4 * GIB));

        let hw = HardwareProfile {
            cpu_brand: "AMD Ryzen AI Max+ 395".into(),
            physical_cores: 16,
            logical_cores: 32,
            ram_total_bytes: 64 * GIB,
            ram_available_bytes: Some(50 * GIB),
            pagefile_bytes: None,
            gpus: vec![apu],
        };
        let rec = recommend_local_tier(&hw);
        // Must use 64 GiB unified RAM (70% = 44.8 GiB), never 64 + 4 or 64 + 32!
        assert!(rec.effective_budget_bytes < 48 * GIB, "double-counted APU memory: {}", rec.effective_budget_bytes);
        assert!(rec.advisories.iter().any(|a| a.contains("카브아웃") || a.contains("이중")), "{:?}", rec.advisories);

        let dgpu =
            parse_amd_drm_gpu("AMD Radeon RX 7900 XTX", Some(&format!("{}\n", 24 * GIB)), Some(&format!("{}\n", 2 * GIB)), Some(&format!("{}\n", 16 * GIB)), false, 32 * GIB)
                .unwrap();
        assert_eq!(dgpu.topology, MemoryTopology::Discrete);
        assert_eq!(dgpu.dedicated_carveout_bytes, None);
        assert_eq!(dgpu.vram_total_bytes, 24 * GIB);
        assert_eq!(dgpu.vram_free_bytes, Some(22 * GIB));
    }

    #[test]
    fn parse_macos_sp_displays_and_nvidia_csv() {
        let json = r#"{
            "SPDisplaysDataType": [
                {
                    "sppci_model": "AMD Radeon Pro 5500M",
                    "spdisplays_vendor": "sppci_vendor_amd",
                    "spdisplays_vram": "8 GB"
                },
                {
                    "sppci_model": "Intel UHD Graphics 630",
                    "spdisplays_vendor": "sppci_vendor_intel",
                    "spdisplays_vram_shared": "1536 MB"
                }
            ]
        }"#;
        let gpus = parse_macos_sp_displays_json(json);
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].vendor, GpuVendor::Amd);
        assert_eq!(gpus[0].topology, MemoryTopology::Discrete);
        assert_eq!(gpus[0].vram_total_bytes, 8 * GIB);
        assert_eq!(gpus[1].vendor, GpuVendor::Intel);
        assert_eq!(gpus[1].topology, MemoryTopology::Unified);
        assert_eq!(gpus[1].vram_total_bytes, 1536 * MIB);

        let nv = parse_nvidia_smi_csv("NVIDIA GeForce RTX 4090, 24564, 22100\n");
        assert_eq!(nv.len(), 1);
        assert_eq!(nv[0].vendor, GpuVendor::Nvidia);
        assert_eq!(nv[0].topology, MemoryTopology::Discrete);
        assert_eq!(nv[0].vram_total_bytes, 24564 * MIB);
        assert_eq!(nv[0].vram_free_bytes, Some(22100 * MIB));
    }

    #[test]
    fn decode_windows_reg_vram_qword_over_4gib() {
        let vram_24g: u64 = 24 * GIB;
        assert_eq!(decode_reg_vram_qword(&vram_24g.to_le_bytes()), Some(vram_24g));
        let vram_12g: u64 = 12 * GIB;
        assert_eq!(decode_reg_vram_qword(&vram_12g.to_le_bytes()), Some(vram_12g));
        let dword_2g: u32 = 2 * (GIB as u32);
        assert_eq!(decode_reg_vram_qword(&dword_2g.to_le_bytes()), Some(2 * GIB));
        assert_eq!(decode_reg_vram_qword(&0u64.to_le_bytes()), None);
        assert_eq!(decode_reg_vram_qword(&[1, 2, 3]), None);
    }

    #[test]
    fn recommend_local_tier_across_unified_discrete_and_low_pagefile() {
        let apple_gpu = |ram: u64| GpuDevice {
            name: "Apple Silicon".into(),
            vendor: GpuVendor::Apple,
            vram_total_bytes: ram * 3 / 4,
            vram_free_bytes: None,
            dedicated_carveout_bytes: None,
            topology: MemoryTopology::Unified,
        };
        let hw_8g = HardwareProfile {
            cpu_brand: "Apple M2".into(),
            physical_cores: 8,
            logical_cores: 8,
            ram_total_bytes: 8 * GIB,
            ram_available_bytes: Some(4 * GIB),
            pagefile_bytes: None,
            gpus: vec![apple_gpu(8 * GIB)],
        };
        let rec_8g = recommend_local_tier(&hw_8g);
        assert_eq!(rec_8g.effective_budget_bytes, GIB);
        assert_eq!((rec_8g.label.as_str(), rec_8g.max_context_tokens), ("권장 안 함", 0));
        assert!(rec_8g.summary.contains("권하지 않습니다"), "{}", rec_8g.summary);
        assert!(!rec_8g.advisories.is_empty());

        let hw_24g = HardwareProfile {
            cpu_brand: "Apple M4 Pro".into(),
            physical_cores: 12,
            logical_cores: 12,
            ram_total_bytes: 24 * GIB,
            ram_available_bytes: Some(18 * GIB),
            pagefile_bytes: None,
            gpus: vec![apple_gpu(24 * GIB)],
        };
        let rec_24g = recommend_local_tier(&hw_24g);
        assert_eq!(rec_24g.effective_budget_bytes, 17 * GIB);
        assert_eq!(rec_24g.label, "14B Q4_K_M @ 32K");

        let hw_64g = HardwareProfile {
            cpu_brand: "Apple M3 Max".into(),
            physical_cores: 16,
            logical_cores: 16,
            ram_total_bytes: 64 * GIB,
            ram_available_bytes: Some(48 * GIB),
            pagefile_bytes: None,
            gpus: vec![apple_gpu(64 * GIB)],
        };
        let rec_64g = recommend_local_tier(&hw_64g);
        // 64 GiB * 0.70 = 44.8 GiB (tighter than 75% Apple cap of 48 GiB).
        assert_eq!(rec_64g.effective_budget_bytes, 64 * GIB - (64 * GIB * 3 / 10));
        assert_eq!((rec_64g.label.as_str(), rec_64g.max_context_tokens), ("32B Q6_K @ 64K", 65_536));
        assert_eq!(
            rec_64g.summary,
            "이 PC에는 32B 크기까지의 로컬 모델이 맞습니다. 모델을 받을 때 이름에 32B와 Q6_K 표시가 있는 것을 고르고, 한 번에 기억하는 길이(컨텍스트)는 65,536토큰으로 맞추세요. 모델에 쓸 수 있는 메모리 약 44.8GB 중 약 41.5GB를 씁니다."
        );

        let hw_128g = HardwareProfile {
            cpu_brand: "Apple M4 Max".into(),
            physical_cores: 16,
            logical_cores: 16,
            ram_total_bytes: 128 * GIB,
            ram_available_bytes: Some(100 * GIB),
            pagefile_bytes: None,
            gpus: vec![apple_gpu(128 * GIB)],
        };
        let rec_128g = recommend_local_tier(&hw_128g);
        assert_eq!(rec_128g.label, "70B Q4_K_M @ 64K");

        let hw_rtx_low_pf = HardwareProfile {
            cpu_brand: "Intel Core i9".into(),
            physical_cores: 16,
            logical_cores: 24,
            ram_total_bytes: 32 * GIB,
            ram_available_bytes: Some(24 * GIB),
            pagefile_bytes: Some(2 * GIB),
            gpus: vec![GpuDevice {
                name: "NVIDIA GeForce RTX 4090".into(),
                vendor: GpuVendor::Nvidia,
                vram_total_bytes: 24 * GIB,
                vram_free_bytes: Some(23 * GIB),
                dedicated_carveout_bytes: None,
                topology: MemoryTopology::Discrete,
            }],
        };
        let rec_rtx = recommend_local_tier(&hw_rtx_low_pf);
        assert!(rec_rtx.effective_budget_bytes > 20 * GIB && rec_rtx.effective_budget_bytes <= 24 * GIB);
        assert_eq!(rec_rtx.label, "30B-A3B Q4_K_M @ 32K");
        assert!(rec_rtx.advisories.iter().any(|a| a.contains("페이지파일") && a.contains("4GB")), "{:?}", rec_rtx.advisories);
    }

    /// 권하는 모델은 언제나 쓸 수 있는 메모리 안에 들어가야 한다.
    /// 필요한 양은 코드의 표와 따로, 공개된 모델의 파일 크기와 층 수로 계산해 둔 값(GiB)이다.
    #[test]
    fn recommended_model_always_fits_the_budget() {
        let machine = |ram: u64, vendor, vram: u64, topology| HardwareProfile {
            cpu_brand: "CPU".into(),
            physical_cores: 8,
            logical_cores: 8,
            ram_total_bytes: ram * GIB,
            ram_available_bytes: Some(ram * GIB / 2),
            pagefile_bytes: None,
            gpus: vec![GpuDevice { name: "GPU".into(), vendor, vram_total_bytes: vram, vram_free_bytes: None, dedicated_carveout_bytes: None, topology }],
        };
        let mac = |ram: u64| recommend_local_tier(&machine(ram, GpuVendor::Apple, ram * GIB * 3 / 4, MemoryTopology::Unified));
        let card = |vram: u64| recommend_local_tier(&machine(32, GpuVendor::Nvidia, vram * GIB, MemoryTopology::Discrete));
        let cases = [
            (mac(8), "권장 안 함", 0.0),
            (mac(16), "8B Q4_K_M @ 16K", 7.4),
            (mac(24), "14B Q4_K_M @ 32K", 13.8),
            (mac(32), "30B-A3B Q4_K_M @ 32K", 20.7),
            (mac(36), "32B Q4_K_M @ 32K", 26.8),
            (mac(48), "32B Q4_K_M @ 32K", 26.8),
            (mac(64), "32B Q6_K @ 64K", 41.5),
            (mac(128), "70B Q4_K_M @ 64K", 60.0),
            (card(6), "4B Q4_K_M @ 8K", 3.9),
            (card(8), "8B Q4_K_M @ 16K", 7.4),
            (card(12), "8B Q4_K_M @ 32K", 9.6),
            (card(16), "14B Q4_K_M @ 32K", 13.8),
            (card(24), "30B-A3B Q4_K_M @ 32K", 20.7),
            (card(32), "32B Q4_K_M @ 32K", 26.8),
        ];
        for (rec, label, need_gib) in cases {
            assert_eq!(rec.label, label);
            assert!(need_gib * GIB as f64 <= rec.effective_budget_bytes as f64, "{label}: {need_gib} > {}", format_bytes_gib(rec.effective_budget_bytes));
            assert!(rec.summary.ends_with("다.") || rec.summary.ends_with("요."), "{}", rec.summary);
        }
        // 가장 작은 모델은 코딩에 모자라다고 알린다.
        assert!(card(6).summary.contains("간단한 질문"), "{}", card(6).summary);

        // 전용 카드가 없으면 느리다고 문장에서 바로 알리고, 들어가더라도 너무 느린 모델은 권하지 않는다.
        let igpu = |ram: u64| recommend_local_tier(&machine(ram, GpuVendor::Intel, 0, MemoryTopology::Unified));
        let cpu_only = |ram: u64| recommend_local_tier(&HardwareProfile { gpus: vec![], ..machine(ram, GpuVendor::Unknown, 0, MemoryTopology::Unified) });
        for (rec, label) in [
            (igpu(16), "8B Q4_K_M @ 16K"),
            (igpu(32), "30B-A3B Q4_K_M @ 32K"),
            (igpu(64), "30B-A3B Q4_K_M @ 32K"),
            (cpu_only(128), "30B-A3B Q4_K_M @ 32K"),
            // 카드가 너무 작으면 카드가 없는 것과 같다.
            (card(4), "30B-A3B Q4_K_M @ 32K"),
        ] {
            assert_eq!(rec.label, label);
            assert!(rec.summary.contains("답이 느립니다"), "{}", rec.summary);
        }
        for rec in [mac(64), card(8)] {
            assert!(!rec.summary.contains("느립니다"), "{}", rec.summary);
        }
        // 메모리를 읽지 못한 것과 모자란 것은 다르다.
        let unknown = cpu_only(0);
        assert!(unknown.summary.contains("알아내지 못해") && unknown.max_context_tokens == 0, "{}", unknown.summary);
    }

    #[test]
    fn windows_reg_igpu_uses_unified_ram_tier_and_cgroup_subpath_parses() {
        let uhd = classify_windows_reg_gpu("Intel(R) UHD Graphics 630", GpuVendor::Intel, 512 * MIB);
        assert_eq!(uhd.topology, MemoryTopology::Unified);
        assert_eq!(uhd.vram_total_bytes, 0);
        assert_eq!(uhd.dedicated_carveout_bytes, Some(512 * MIB));

        let hw_win_igpu = HardwareProfile {
            cpu_brand: "Intel Core i7-1365U".into(),
            physical_cores: 10,
            logical_cores: 12,
            ram_total_bytes: 32 * GIB,
            ram_available_bytes: Some(24 * GIB),
            pagefile_bytes: Some(8 * GIB),
            gpus: vec![uhd],
        };
        let rec = recommend_local_tier(&hw_win_igpu);
        assert_eq!(rec.effective_budget_bytes, 25 * GIB);
        assert_eq!(rec.label, "30B-A3B Q4_K_M @ 32K", "Intel iGPU must use system RAM tier");
        assert!(rec.summary.contains("답이 느립니다"), "{}", rec.summary);

        let iris = classify_windows_reg_gpu("Intel(R) Iris(R) Xe Graphics", GpuVendor::Intel, GIB);
        assert_eq!((iris.topology, iris.vram_total_bytes, iris.dedicated_carveout_bytes), (MemoryTopology::Unified, 0, Some(GIB)));
        let arc_igpu = classify_windows_reg_gpu("Intel(R) Arc(TM) Graphics", GpuVendor::Intel, 512 * MIB);
        assert_eq!((arc_igpu.topology, arc_igpu.vram_total_bytes), (MemoryTopology::Unified, 0));
        let arc_dgpu = classify_windows_reg_gpu("Intel(R) Arc(TM) A750", GpuVendor::Intel, 8 * GIB);
        assert_eq!((arc_dgpu.topology, arc_dgpu.vram_total_bytes, arc_dgpu.dedicated_carveout_bytes), (MemoryTopology::Discrete, 8 * GIB, None));
        let amd_apu = classify_windows_reg_gpu("AMD Radeon(TM) Graphics", GpuVendor::Amd, 512 * MIB);
        assert_eq!((amd_apu.topology, amd_apu.vram_total_bytes, amd_apu.dedicated_carveout_bytes), (MemoryTopology::Unified, 0, Some(512 * MIB)));
        let amd_apu_2g = classify_windows_reg_gpu("AMD Radeon Graphics", GpuVendor::Amd, 2 * GIB);
        assert_eq!((amd_apu_2g.topology, amd_apu_2g.vram_total_bytes), (MemoryTopology::Unified, 0));
        // 메인보드 설정에서 크게 떼어 둬도 내장은 내장이다.
        for (name, gib) in [
            ("AMD Radeon 780M Graphics", 4),
            ("AMD Radeon 680M", 4),
            ("AMD Radeon(TM) 860M Graphics", 8),
            ("AMD Radeon(TM) 890M Graphics", 8),
            ("AMD Radeon(TM) 8060S Graphics", 32),
            ("AMD Radeon(TM) Graphics", 16),
        ] {
            let g = classify_windows_reg_gpu(name, GpuVendor::Amd, gib * GIB);
            assert_eq!((g.topology, g.vram_total_bytes, g.dedicated_carveout_bytes), (MemoryTopology::Unified, 0, Some(gib * GIB)), "{name}");
        }
        for (name, gib) in [("AMD Radeon RX 7600M XT", 8), ("AMD Radeon HD 8740M", 2), ("Radeon RX Vega 56", 8)] {
            assert_eq!(classify_windows_reg_gpu(name, GpuVendor::Amd, gib * GIB).topology, MemoryTopology::Discrete, "{name}");
        }
        assert_eq!(describe_gpu(&amd_apu), "AMD Radeon(TM) Graphics (시스템 메모리 공유)");
        assert_eq!(describe_gpu(&arc_dgpu), "Intel(R) Arc(TM) A750 (전용 메모리 8GB)");
        let amd_rx550 = classify_windows_reg_gpu("AMD Radeon RX 550", GpuVendor::Amd, 2 * GIB);
        assert_eq!((amd_rx550.topology, amd_rx550.vram_total_bytes), (MemoryTopology::Discrete, 2 * GIB));
        let nv_dgpu = classify_windows_reg_gpu("NVIDIA GeForce RTX 4090", GpuVendor::Nvidia, 24 * GIB);
        assert_eq!((nv_dgpu.topology, nv_dgpu.vram_total_bytes), (MemoryTopology::Discrete, 24 * GIB));

        // Non-finite / non-positive size labels must be rejected cleanly.
        assert_eq!(parse_size_label_bytes("NaN GB"), None);
        assert_eq!(parse_size_label_bytes("inf GB"), None);
        assert_eq!(parse_size_label_bytes("-4 GB"), None);

        // /proc/self/cgroup relative subpath extraction (v2 & v1 memory, rejecting root & traversal).
        assert_eq!(parse_proc_self_cgroup("0::/kubepods/burstable/pod1/c1\n"), (Some("kubepods/burstable/pod1/c1".into()), None));
        assert_eq!(parse_proc_self_cgroup("0::/\n"), (None, None));
        assert_eq!(parse_proc_self_cgroup("10:cpu,memory:/docker/abc123\n7:memory_extra:/skip\n"), (None, Some("docker/abc123".into())));
        assert_eq!(parse_proc_self_cgroup("0::/../../etc\n8:memory:/../escape\n"), (None, None));
    }
}
