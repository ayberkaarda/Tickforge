<div align="center">

# Tickforge

**Limit ve piyasa emirlerini tek çekirdekte fiyat-zaman önceliğiyle eşleştiren, işlemleri ve derinliği canlı bir web terminaline akıtan ve dürüst gecikme ölçümleri yayımlayan, deterministik bir Rust eşleştirme motoru.**

[English](README.md) | Türkçe

[![CI](https://github.com/ayberkaarda/Tickforge/actions/workflows/ci.yml/badge.svg)](https://github.com/ayberkaarda/Tickforge/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

<img src="docs/images/terminal-sweep.png" alt="Süpürme anında Tickforge web terminali: manşet, son fiyat, derinlik grafiği, emir defteri, gecikme paneli ve işlem şeridi" width="900">

</div>

> **Durum.** P0-P5 aşamaları tamamlandı: temel ve optimize edilmiş defterli motor, deterministik tekrar oynatmalı iş parçacıklı çalışma zamanı, sıra numaralı piyasa verisi akışına sahip ağ geçidi, botlar, Engine sayfasıyla birlikte web terminali ve bir gözlemlenebilirlik profili. İsteğe bağlı modüller M6 (özellik testleri), M3 (kendi kendine işlem engelleme ve risk), M1 (günlük ve anlık görüntüler) ve M4 (gecikme laboratuvarı) da tamamlandı. Bkz. [Proje durumu](#proje-durumu).

**Göz atmaya değer:**

- **Sıfır ayırmalı, temel sürüme karşı fuzz edilen yoğun emir defteri.** Optimize defter tick indeksli bir seviye dizisi, bir doluluk bit haritası ve her seviye için gömülü listeli bir emir slab'i tutar; sayan bir ayırıcı, ısınmadan sonraki 400 bin komutta 0 ayırma gösterir (`BTreeMap` temel sürüm yaklaşık 42 bin yapar). Bir diferansiyel test, aynı 1M komutluk tohumlu akışı iki defterden ve dar bir 64 tick'lik pencereden geçirip her olayı karşılaştırır ([ADR 0003](docs/adr/0003-optimised-book.md)).
- **Deterministik tekrar oynatma.** Motor tek iş parçacıklıdır ve async kod içermez. Kaydedilmiş 1.000.000 komutluk bir akış, iki defterde de, halka tamponlarıyla ya da onlarsız, aynı çıktı özetini verir: `0x9b98f41b573bc4c5`.
- **Miri ile denetlenen kendi SPSC halkası.** Ağ geçidi ve motor yalnızca önceden ayrılmış, önbellek dolgulu, Release/Acquire sıralamalı tek üretici/tek tüketici halkalarıyla konuşur; CI, halkanın testlerini katı provenance ile miri altında çalıştırır ([ADR 0002](docs/adr/0002-spsc-ring-buffer.md)).
- **Kendi testlerinde saldırıya uğrayan bir ağ geçidi.** Sel saldırıları, bozuk ve aşırı büyük girdiler ve oturumlar arası kurcalama saldırı testleriyle kapsanır: hız sınırları, boyut sınırları, bağlantı ve abonelik tavanları, sahiplik denetimi, bağlantı kopunca iptal ve `overloaded` reddi olarak geri basınç ([docs/PROTOCOL.md](docs/PROTOCOL.md)).
- **60 fps Canvas terminali.** Derinlik grafiği, merdiven ve işlem şeridi, birleştirilmiş bir akıştan (her seviyenin son derinliği 50 ms'de bir) her animasyon karesinde Canvas'a çizilir; her mesaj bir sıra numarası taşır, böylece istemci boşlukları fark edip anlık görüntüden yeniden eşitlenir.
- **Dürüst gecikme ölçümleri.** p50, p99, p99.9 ve en yüksek değerli HDR histogramları, eşgüdümlü atlamayı (coordinated omission) sayan açık döngülü bir yük testi ve paylaşımlı bir makinede kuyruğun nereden geldiğini anlatan yazılı bir inceleme ([docs/OBSERVABILITY.md](docs/OBSERVABILITY.md#tail-latency)).
- **Tam sayılarla fiyat-zaman önceliği.** Her fiyat seviyesinde katı FIFO, miktarı artıran bir değişiklik kuyruktaki yerini kaybeder; fiyat ve miktarlar tam sayı tick ve lot değerleridir, asla kayan nokta değildir.

## Demo

En üstteki görüntü, demo botları çalışırken bir balina süpürmesi anındaki terminaldir: piyasa yapıcılar fiyat verdikçe derinlik grafiği nefes alır, işlem şeridi akar, saniyedeki emir sayacı ve gecikme paneli canlı güncellenir ve büyük bir piyasa emri, yapıcılar yeniden fiyat verene kadar birkaç seviyeyi temizler. Kendiniz başlatmak için [Hızlı başlangıç](#hızlı-başlangıç) bölümündeki komutları kullanın.

<table>
  <tr>
    <td width="50%"><img src="docs/images/engine.png" alt="Engine sayfası: ağ geçidinden piyasa verisine emir yolu, temel ve yoğun defter kıyaslama sonuçları, determinizm kanıtı ve makine özellikleri"></td>
    <td width="50%"><img src="docs/images/grafana.png" alt="Grafana panosu: saniyedeki emir, aşamalara göre eşleştirme gecikmesi yüzdelikleri, halka doluluğu ve defter derinliği"></td>
  </tr>
  <tr>
    <td align="center">Engine sayfası (<code>/engine</code>): emir yolu, kıyaslamalar, determinizm kanıtı</td>
    <td align="center">Gözlemlenebilirlik profilindeki Grafana panosu</td>
  </tr>
</table>

![Gecikme laboratuvarı sayfası: yüzdelik merdivenli canlı gecikme histogramı, zaman içinde gecikme, halka doluluğu, önce/sonra karşılaştırmaları ve iki defterin alev grafikleri](docs/images/latency.png)

*Gecikme laboratuvarı (`/latency`): canlı hizmet süresi histogramı ve yüzdelik merdiveni, saniyelik yüzdelikler, halka doluluğu, kaydedilmiş önce/sonra ve koordineli ihmal karşılaştırmaları, her sürüm için CPU alev grafikleri.*

## Özellikler

Her maddenin durumu belirtilmiştir: **yapıldı** ya da **planlandı**.

- **Sembol başına emir defteri;** fiyat seviyeleri, FIFO kuyrukları ve emir kimliğiyle O(1) iptal: yapıldı (P1).
- **Emir türleri:** limit, piyasa, iptal ve iptal-değiştir (amend): yapıldı (P1).
- **Değişmez denetleyicisi** debug derlemelerinde (her olaydan sonra en iyi alış en iyi satıştan düşük, seviye toplamları emirlerin toplamına eşit): yapıldı (P1).
- **Halka tamponlu motor iş parçacığı,** sıralayıcı ve deterministik tekrar oynatma testi: yapıldı (P2).
- **Ağ geçidi:** WebSocket ve REST emir girişi, işlem raporları, sıra numaralı anlık görüntü ve delta akışı, boşluk kurtarma, arayüz istemcileri için birleştirme: yapıldı (P3).
- **Botlar:** rastgele yürüyüş şeklindeki adil değer çevresinde fiyat veren ve envantere göre kayan piyasa yapıcılar, Poisson alıcılar ve defteri ara sıra süpüren bir "balina": yapıldı (P4).
- **Web terminali:** derinlik grafiği, emir merdiveni, işlem şeridi, verim sayacı, gecikme paneli ve kendi emirlerim paneli; ayrıca emir yolunu ve kıyaslama sonuçlarını gösteren bir Engine sayfası: yapıldı (P4, P5).
- **Performans turu ve gözlemlenebilirlik:** `BTreeMap` temel sürümün yanında yoğun tick dizili defter, criterion kıyaslamaları ve bir yük aracı, Prometheus, Tempo ve hazır kurulu bir Grafana panosuna giden OpenTelemetry metrik ve izleri: yapıldı (P5).
- **Özellik tabanlı testler:** rastgele emir akışlarını iki defterden ve basit bir referans motordan geçirir: yapıldı (M6).
- **Kendi kendine işlem engelleme ve işlem öncesi risk** (STP modları, emir büyüklüğü, nominal tutar, fiyat bantları, pozisyon limitleri, hesap başına): yapıldı (M3).
- **Anlık görüntülü olay kaynaklı günlük:** her komut motor iş parçacığının dışında, toplu fsync ile günlüğe yazılır; defterin düzenli anlık görüntüleri alınır ve bir çökmeden sonra defter birebir aynı duruma kurtarılır (akışın ortasında süreç öldürülerek test edilir): yapıldı (M1).
- **Gecikme laboratuvarı sayfası:** yüzdelik merdivenli canlı bir HDR histogramı, saniyelik p50/p99/p99.9, motor halkalarının doluluğu, yük aracından önce/sonra ve kapalı/açık döngü karşılaştırmaları ve her sürüm için kaydedilen iki defterin CPU alev grafikleri (`scripts/flamegraph.sh`): yapıldı (M4).
- **Diğer fikirler:** gelişmiş emir türleri, daha fazla bot stratejisi, geçmiş veri tekrarı ve çoklu sembol parçalama: takvime alınmadı.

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
| engine | `crates/engine` | Rust, async yok, ısınmadan sonra sıcak yolda ayırma yok; varsayılan olarak yoğun tick dizili defter, karşılaştırma için `BTreeMap` temel sürüm |
| ring | `crates/ring` | SPSC halka tamponu, ikinin kuvveti kapasite, önbellek dolgulu baş ve kuyruk |
| gateway | `crates/gateway` | Axum ve tokio, WebSocket ve REST; arayüz için JSON, botlar için kompakt ikili kodlama |
| bots | `crates/bots` | Piyasa yapıcı, alıcı ve balina botları |
| web | `web/` | Next.js, derinlik grafiği ve merdiven için Canvas, gecikme histogramları için ECharts |
| deploy | `deploy/` | Docker Compose |
| CI | `.github/workflows` | GitHub Actions: fmt, `-D warnings` ile clippy, testler |

## Hızlı başlangıç

Ağ geçidi ve web terminali tek komutla başlar:

```sh
docker compose -f deploy/docker-compose.yml up --build
```

Piyasa yapıcı, alıcı ve balina botları için `demo` profilini; OpenTelemetry Collector, Prometheus, Tempo ve hazır kurulu bir Grafana panosu için `observability` profilini ekleyin:

```sh
docker compose -f deploy/docker-compose.yml --profile demo --profile observability up --build
```

| Servis | Port | Profil | Değiştirme |
|---|---|---|---|
| Gateway (REST, `/ws`, `/ws/bin`) | 8080 | varsayılan | `TICKFORGE_GATEWAY_PORT` |
| Web terminali (`/`, `/engine`) | 3000 | varsayılan | `TICKFORGE_WEB_PORT` |
| Grafana (anonim izleyici, "Tickforge gateway" panosu) | 3001 | observability | `TICKFORGE_GRAFANA_PORT` |
| Prometheus | 9090 | observability | `TICKFORGE_PROMETHEUS_PORT` |
| OTLP/HTTP (collector) | 4318 | observability | `TICKFORGE_OTLP_PORT` |

Portlar `127.0.0.1` üzerinde yayımlanır; `TICKFORGE_PUBLISH_IP` onları dışarı açar, ancak kimlik doğrulaması olmayan OTLP alıcısı yalnızca `TICKFORGE_OTLP_PUBLISH_IP` ile taşınır. Terminalin tarayıcı WebSocket bağlantıları `TICKFORGE_GATEWAY_PORT` değerini izler. Botların yayımlanan portu yoktur. Metrikler, izler, günlükler ve ayarları [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md) dosyasında anlatılır.

Yerel ağdan erişim için `TICKFORGE_PUBLISH_IP=0.0.0.0` ayarlayın. Yerel ağ adı
kullanıyorsanız terminalin tam Origin değerini açıkça belirtin. Örneğin,
`TICKFORGE_ALLOWED_ORIGINS=http://mybox.lan:3000` ayarlayın.
`TICKFORGE_PUBLIC_WS` boşsa terminal, sayfayı sunan makinenin 8080 portuna
bağlanır. WebSocket bağlantılarında `Host` ile eşleşen geri döngü dışındaki
IP adreslerine otomatik olarak izin verilir.
[Tarayıcı Origin kuralları](docs/PROTOCOL.md#browser-origins).

Rust tarafında doğrudan çalışmak için:

```sh
cargo test --workspace
```

## Kıyaslamalar

İki defter aynı `Book` trait'i arkasında çalışır: P1'deki `BTreeMap` **temel** (baseline) defter ve P5'teki **yoğun** (dense) tick dizili defter ([ADR 0003](docs/adr/0003-optimised-book.md)). Yük aracı, 100.000 ısınma komutundan sonra tohumlu tekrar akışından 1.000.000 komutu (limit, piyasa, iptal, değiştirme, ret) iş parçacıklı çalışma zamanından geçirir: üretici iş parçacığı, gelen SPSC halkası, motor iş parçacığı, giden SPSC halkası, okuyucu iş parçacığı; iş parçacıkları çekirdeğe sabitlenmemiştir. Gecikme komut başınadır; gönderim anından o komutun ilk olayının geri okunmasına kadar, mikrosaniye cinsinden, bir HDR histogramından alınır. Her satır 3 çalıştırmanın medyanıdır.

| Defter | Mod | Motor boştayken | Emir/sn | p50 (µs) | p99 (µs) | p99.9 (µs) | En yüksek (µs) |
|---|---|---|---|---|---|---|---|
| baseline | kapalı döngü (1.024 uçuşta) | busy-spin | 14,62M | 68,22 | 107,33 | 147,20 | 166,01 |
| dense | kapalı döngü (1.024 uçuşta) | busy-spin | **19,51M** | 0,60 | 57,92 | 552,96 | 710,65 |
| baseline | açık döngü, 1,0M/sn | 1.024 yoklama döner, sonra park eder | 1,00M | 0,70 | 687,62 | 3.276,80 | 4.194,30 |
| dense | açık döngü, 1,0M/sn | 1.024 yoklama döner, sonra park eder | 1,00M | 0,60 | 813,05 | 2.996,22 | 3.960,83 |
| baseline | açık döngü, 1,0M/sn | busy-spin | 1,00M | 0,90 | 1.262,59 | 2.904,06 | 3.627,01 |
| dense | açık döngü, 1,0M/sn | busy-spin | 1,00M | 0,60 | 910,85 | 3.186,69 | 3.923,97 |

Kapalı döngü en yüksek verimi ölçer; gecikmesi gerçek gönderim anında damgalandığı için eşgüdümlü atlamadan etkilenir. Açık döngü saniyede 1.000.000'luk sabit bir takvimi izler ve *planlanan* gönderim anından ölçer; böylece herhangi bir duraklamanın arkasındaki kuyruklanma da sayılır. Bu yükte iki defter de yetişir; kuyruğu defter değil, sabitlenmemiş iş parçacıklarıyla meşgul bir masaüstündeki işletim sistemi zamanlaması belirler.

- **Yalnızca defter (criterion, medyan verim):** temel → yoğun; ekleme 12,6M → 34,7M komut/sn (2,8x), iptal 11,9M → 42,2M (3,5x), eşleştirme 17,2M → 20,5M (1,2x), 100 bin tohumlu komutun tekrarı 12,4M → 30,2M (2,4x).
- **Isınmadan sonra sıfır ayırma:** sayan bir global ayırıcı, 100.000 komutluk ısınmadan sonraki 400.000 komutta yoğun defter için 0 ayırma görür; temel sürüm 42.398 ayırma yapar.
- **Determinizm:** `cargo test -p engine --release determinism`, 1.000.000 komutu (18.478.244 günlük baytı, 2.056.225 olay, 377.841 işlem, 512 bekleyen emir, 0 sıra boşluğu) iş parçacıklı çalışma zamanından ve doğrudan, iki defterle ve 64 tick'lik yoğun bir pencereyle tekrar oynatır; beş çalıştırmanın hepsi `0x9b98f41b573bc4c5` özetini verir.

**Makine:** AMD Ryzen 5 7600 (6 çekirdek / 12 iş parçacığı), Windows 11 Pro 10.0.26300, rustc 1.99.1, thin LTO'lu release derleme, 9 Aralık 2026'da ölçüldü.

Bu sayılar boşta, yalıtılmış bir kıyaslama makinesinde değil, başka uygulamaların çalıştığı bir masaüstünde ölçüldü; bu yüzden mutlak değerler gürültülüdür, defterler arasındaki oranlar ise çalıştırmalar boyunca korundu. Yeniden üretmek için:

```sh
bash scripts/loadtest.sh      # yük aracı, docs/benchmarks/results.md dosyasını yeniden yazar
cargo bench -p engine         # criterion: add, cancel, match, replay
```

Tam rapor [docs/benchmarks/results.md](docs/benchmarks/results.md) dosyasındadır; aynı rakamlar terminalin Engine sayfasında da yer alır. Demo botları altında ağ geçidinden geçen gecikme ve kuyruğun nereden geldiği [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md#tail-latency) dosyasındadır.

## Test ve kalite kapıları

| Kapı | Komut | Ne çalıştırır |
|---|---|---|
| biçim | `cargo fmt --check` | rustfmt |
| lint | `cargo clippy --workspace -- -D warnings` | uyarıların hata sayıldığı clippy |
| testler | `cargo test --workspace` | birim ve senaryo testleri |
| determinizm | `cargo test -p engine --release determinism` | 1M komutluk tohumlu akışın iki defterden tekrarı, sabitlenmiş çıktı özeti |

Pull request'ler ve `main` push'ları bu kapıları CI'da çalıştırır; bir pull request yalnızca CI yeşilse birleştirilir.

## Proje durumu

| Aşama | Kapsam | Durum |
|---|---|---|
| P0 | İskelet: Cargo çalışma alanı, Next.js uygulaması, Compose, CI | Yapıldı |
| P1 | Defter ve eşleştirme (BTreeMap temel sürüm), senaryo testleri, değişmez denetleyicisi | Yapıldı |
| P2 | Motor iş parçacığı, halka tamponları, sıralayıcı, deterministik tekrar | Yapıldı |
| P3 | Ağ geçidi ve piyasa verisi, anlık görüntü ve delta akışı, boşluk kurtarma | Yapıldı |
| P4 | Botlar ve web terminali | Yapıldı |
| P5 | Performans turu (yoğun defter), kıyaslamalar, Engine sayfası, gözlemlenebilirlik profili | Yapıldı |
| M6 | Referans motora karşı özellik tabanlı testler | Yapıldı |
| M3 | Kendi kendine işlem engelleme ve işlem öncesi risk | Yapıldı |
| M1 | Olay kaynaklı günlük ve anlık görüntüler | Yapıldı |
| M4 | Gecikme laboratuvarı sayfası | Yapıldı |

Güncel durum [docs/STATUS.md](docs/STATUS.md) dosyasında izlenir.

### Tasarım kararları

Mimari karar kayıtları [docs/adr/](docs/adr/) altında tutulur; şablon [docs/adr/0000-template.md](docs/adr/0000-template.md) dosyasıdır.

- [ADR 0001: Emir defteri veri yapıları](docs/adr/0001-order-book-data-structures.md)
- [ADR 0002: Geçit ile motor arasındaki SPSC halka tamponu](docs/adr/0002-spsc-ring-buffer.md)
- [ADR 0003: Optimize edilmiş emir defteri](docs/adr/0003-optimised-book.md)
- [ADR 0004: Eşleştirme motorunda kendi kendine işlem engelleme](docs/adr/0004-self-trade-prevention.md)
- [ADR 0005: Girdi günlüğü ve defter anlık görüntüleri](docs/adr/0005-input-journal-and-snapshots.md)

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
| [docs/PROTOCOL.md](docs/PROTOCOL.md) | Ağ geçidi protokolü: REST ve WebSocket mesajları, piyasa verisi akışı, boşluk kurtarma, sınırlar |
| [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md) | Metrikler, izler ve günlükler, gözlemlenebilirlik profili, kuyruk gecikmesi bulguları |
| [docs/benchmarks/results.md](docs/benchmarks/results.md) | Makine özellikleriyle yük aracı sonuçları |
| [docs/adr/0003-optimised-book.md](docs/adr/0003-optimised-book.md) | Yoğun emir defteri tasarımı, criterion kıyaslamaları, ayırma ve determinizm denetimleri |
| [docs/STATUS.md](docs/STATUS.md) | Güncel aşama, açık pull request, son CI sonucu, sonraki adım |
| [docs/adr/](docs/adr/) | Mimari karar kayıtları ve şablon |

## Katkı

Bu kişisel bir portfolyo projesidir ve şu an dışarıdan katkıya açık değildir; issue ve öneriler memnuniyetle karşılanır. Çalışma, değişiklik başına bir dal ve küçük odaklı commit'lerle yürür; bir değişiklik yalnızca yukarıdaki kapılar yeşilse birleştirilir.

## Lisans

[MIT Lisansı](LICENSE) altında yayımlanmıştır.
