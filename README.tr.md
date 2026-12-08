<div align="center">

# Tickforge

**Limit ve piyasa emirlerini tek çekirdekte fiyat-zaman önceliğiyle eşleştiren, işlemleri ve derinliği canlı bir web terminaline akıtan ve dürüst gecikme ölçümleri yayımlayan, deterministik bir Rust eşleştirme motoru.**

[English](README.md) | Türkçe

[![CI](https://github.com/ayberkaarda/Tickforge/actions/workflows/ci.yml/badge.svg)](https://github.com/ayberkaarda/Tickforge/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

<img src="docs/images/terminal-sweep.png" alt="Süpürme anında Tickforge web terminali: manşet, son fiyat, derinlik grafiği, emir defteri, gecikme paneli ve işlem şeridi" width="900">

</div>

> **Geliştirme sürüyor.** Proje P0 iskelet aşamasında: çalışma alanı, web uygulaması, Compose kurulumu ve CI yerleştiriliyor. Aşağıda anlatılan motor, ağ geçidi, botlar ve terminal planlanmıştır, henüz yazılmadı. Bkz. [Proje durumu](#proje-durumu).

**Göz atmaya değer:**

- **Tasarımdan gelen determinizm.** Motor tek iş parçacıklıdır ve async kod içermez; aynı girdi dizisi her zaman aynı çıktı dizisini üretir. Bir girdi günlüğünün bayt düzeyinde aynı çıktıyı verdiğini doğrulayan bir tekrar oynatma testi planlanmıştır.
- **Fiyat-zaman önceliği.** Her fiyat seviyesinde katı FIFO; miktarı artıran bir değişiklik kuyruktaki yerini kaybeder.
- **O(1) iptal.** Emirler, her seviye için bir slab içinde çift bağlı liste olarak tutulur ve emir kimliğinden slab yuvasına önceden boyutlandırılmış bir indeks vardır.
- **Kilitsiz aktarım.** Ağ geçidi ve motor yalnızca önceden ayrılmış SPSC halka tamponlarıyla konuşur; sıcak yolda kilit yoktur.
- **Tam sayı aritmetiği.** Fiyat ve miktarlar tam sayı tick ve lot değerleridir, asla kayan nokta değildir.
- **Dürüst gecikme ölçümleri.** Planlandı: p50, p99, p99.9 ve en yüksek değeri raporlayan bir HDR histogramı; kıyaslama yazısında eşgüdümlü atlama (coordinated omission) açıkça belirtilecek.
- **Boğulmayan bir arayüz.** Piyasa verisi birleştirilir (her seviyenin son derinliği 50 ms'de bir, işlemler toplu), her giden mesaj motorun sıra numarasını taşır; istemciler boşlukları fark edip anlık görüntüden yeniden eşitlenir.

## Demo

Terminal ve botlar çalışır hale geldiğinde buraya kısa bir kayıt eklenecek (planlandı, P4 aşaması). Hedeflenen 60 saniyelik tur: piyasa yapıcılar fiyat verdikçe derinlik grafiği nefes alır, işlem şeridi akar, saniyedeki emir sayacı ve p99 gecikme paneli canlı güncellenir ve elle verilen büyük bir piyasa emri, yapıcılar yeniden fiyat verene kadar birkaç seviyeyi süpürür.

## Özellikler

Her maddenin durumu belirtilmiştir: **yapıldı** ya da **planlandı**.

- **Sembol başına emir defteri;** fiyat seviyeleri, FIFO kuyrukları ve emir kimliğiyle O(1) iptal: planlandı (P1).
- **Emir türleri:** limit, piyasa, iptal ve iptal-değiştir (amend): planlandı (P1).
- **Değişmez denetleyicisi** debug derlemelerinde (her olaydan sonra en iyi alış en iyi satıştan düşük, seviye toplamları emirlerin toplamına eşit): planlandı (P1).
- **Halka tamponlu motor iş parçacığı,** sıralayıcı ve deterministik tekrar oynatma testi: planlandı (P2).
- **Ağ geçidi:** WebSocket ve REST emir girişi, işlem raporları, sıra numaralı anlık görüntü ve delta akışı, boşluk kurtarma, arayüz istemcileri için birleştirme: planlandı (P3).
- **Botlar:** rastgele yürüyüş şeklindeki adil değer çevresinde fiyat veren ve envantere göre kayan piyasa yapıcılar, Poisson alıcılar ve defteri ara sıra süpüren bir "balina": planlandı (P4).
- **Web terminali:** derinlik grafiği, emir merdiveni, işlem şeridi, verim sayacı, gecikme paneli ve kendi emirlerim paneli: planlandı (P4).
- **Performans turu ve gözlemlenebilirlik:** yoğun diziyle fiyat indeksi, kıyaslamalar, OpenTelemetry metrikleri: planlandı (P5).
- **İsteğe bağlı modüller:** olay kaynaklı günlük, gelişmiş emir türleri, kendi kendine işlem engelleme ve işlem öncesi risk, gecikme laboratuvarı sayfası, daha fazla bot stratejisi, referans motora karşı özellik tabanlı testler, geçmiş veri tekrarı ve çoklu sembol parçalama: hepsi planlandı.

## Mimari

```mermaid
flowchart LR
  subgraph Clients
    WEB["Web terminal<br/>Next.js + Canvas/WebGL"]
    BOTS["Bots<br/>market makers, takers"]
  end
  subgraph Gateway["Gateway (Axum, tokio)"]
    WSIN["WS / REST order entry<br/>validation, rate limit"]
    MD["Market-data publisher<br/>WS fan-out, conflation"]
  end
  subgraph Core["Engine thread (pinned core)"]
    RBIN[["Inbound ring buffer<br/>SPSC, pre-allocated"]]
    SEQ["Sequencer<br/>assigns seq no."]
    ME["Matching engine<br/>price-time priority"]
    RBOUT[["Outbound ring buffer"]]
  end
  JRN[("Journal (M1)<br/>append-only file")]
  OTEL["OTel → Prometheus / Grafana"]

  WEB -- orders --> WSIN
  BOTS -- orders --> WSIN
  WSIN --> RBIN --> SEQ --> ME --> RBOUT --> MD
  MD -- "trades, L2 deltas" --> WEB
  MD -- fills --> BOTS
  SEQ -. "M1" .-> JRN
  Gateway -.-> OTEL
```

Emirler ağ geçidinden girer, gelen halka tamponu üzerinden motor iş parçacığına geçer, sıralanır ve eşleştirilir, ardından giden halka tamponu üzerinden piyasa verisi yayımcısına çıkar. Tam kritik yol sıra diyagramı, bileşenler ve mesaj listesi [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) dosyasındadır.

## Teknoloji yığını

| Bileşen | Yol | Yığın |
|---|---|---|
| engine | `crates/engine` | Rust, async yok, ısınmadan sonra sıcak yolda ayırma yok; `BTreeMap` temel sürüm, sonra yoğun tick dizisi |
| ring | `crates/ring` | SPSC halka tamponu, ikinin kuvveti kapasite, önbellek dolgulu baş ve kuyruk |
| gateway | `crates/gateway` | Axum ve tokio, WebSocket ve REST; arayüz için JSON, botlar için kompakt ikili kodlama |
| bots | `crates/bots` | Piyasa yapıcı, alıcı ve balina botları |
| web | `web/` | Next.js, derinlik grafiği ve merdiven için Canvas, gecikme histogramları için ECharts |
| deploy | `deploy/` | Docker Compose |
| CI | `.github/workflows` | GitHub Actions: fmt, `-D warnings` ile clippy, testler |

## Hızlı başlangıç

Her şeyin tek komutla çalışması planlanıyor. Compose kurulumu gelene kadar bu bölüm hedefi anlatır.

```sh
docker compose -f deploy/docker-compose.yml up --build
```

| Servis | Port |
|---|---|
| Gateway | 8080 |
| Web terminali | 3000 |

Rust tarafında doğrudan çalışmak için:

```sh
cargo test --workspace
```

## Kıyaslamalar

Belirlenecek. Plan; temel ve optimize edilmiş motoru karşılaştıran (tek çekirdekte saniyedeki emir, p50, p99 ve p99.9 eşleştirme gecikmesi) ve makine özelliklerini içeren, `cargo bench` ve bağımsız bir yük aracıyla üretilen yayımlanmış bir tablodur.

## Test ve kalite kapıları

| Kapı | Komut | Ne çalıştırır |
|---|---|---|
| biçim | `cargo fmt --check` | rustfmt |
| lint | `cargo clippy --workspace -- -D warnings` | uyarıların hata sayıldığı clippy |
| testler | `cargo test --workspace` | birim ve senaryo testleri |
| determinizm | `cargo test -p engine --release determinism` | kaydedilmiş girdi günlüğünün tekrarı, planlandı (P2) |

Pull request'ler ve `main` push'ları bu kapıları CI'da çalıştırır; bir pull request yalnızca CI yeşilse birleştirilir.

## Proje durumu

| Aşama | Kapsam | Durum |
|---|---|---|
| P0 | İskelet: Cargo çalışma alanı, Next.js uygulaması, Compose, CI | Sürüyor |
| P1 | Defter ve eşleştirme (BTreeMap temel sürüm), senaryo testleri, değişmez denetleyicisi | Planlandı |
| P2 | Motor iş parçacığı, halka tamponları, sıralayıcı, deterministik tekrar | Planlandı |
| P3 | Ağ geçidi ve piyasa verisi, anlık görüntü ve delta akışı, boşluk kurtarma | Planlandı |
| P4 | Botlar ve web terminali | Planlandı |
| P5 | Performans turu, kıyaslamalar, gözlemlenebilirlik | Planlandı |

Güncel durum [docs/STATUS.md](docs/STATUS.md) dosyasında izlenir.

### Tasarım kararları

Mimari karar kayıtları [docs/adr/](docs/adr/) altında tutulur; şablon [docs/adr/0000-template.md](docs/adr/0000-template.md) dosyasıdır.

- [ADR 0001: Emir defteri veri yapıları](docs/adr/0001-order-book-data-structures.md)
- [ADR 0002: Geçit ile motor arasındaki SPSC halka tamponu](docs/adr/0002-spsc-ring-buffer.md)

Planlanan konu: birleştirme.

## Proje yapısı

```text
Tickforge/
├── crates/
│   ├── engine/            Emir defteri ve eşleştirme motoru
│   ├── ring/              SPSC halka tamponu
│   ├── gateway/           Axum WebSocket ve REST emir girişi, piyasa verisi dağıtımı
│   └── bots/              Piyasa yapıcı, alıcı ve balina botları
├── web/                   Next.js işlem terminali
├── deploy/                Docker Compose kurulumu
├── scripts/               Duman testi ve yük testi betikleri
├── docs/                  Mimari, durum, ADR'ler
└── .github/workflows/     CI
```

## Dokümantasyon

| Doküman | İçerik |
|---|---|
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Sistem diyagramı, kritik yol, bileşenler, mesajlar, tasarım ilkeleri |
| [docs/STATUS.md](docs/STATUS.md) | Güncel aşama, açık pull request, son CI sonucu, sonraki adım |
| [docs/adr/](docs/adr/) | Mimari karar kayıtları ve şablon |

## Katkı

Bu kişisel bir portfolyo projesidir ve şu an dışarıdan katkıya açık değildir; issue ve öneriler memnuniyetle karşılanır. Çalışma, değişiklik başına bir dal ve küçük odaklı commit'lerle yürür; bir değişiklik yalnızca yukarıdaki kapılar yeşilse birleştirilir.

## Lisans

[MIT Lisansı](LICENSE) altında yayımlanmıştır.
