<img src="docs/assets/court-monitor-icon.png" alt="달력 안에 법의 저울을 담은 Court Monitor 아이콘" width="72" height="72">

# Court Monitor · 사건 일정 관리

대한민국 법원의 사건 기일과 판결 결과를 조회하는 설치형 프로그램입니다. Synology NAS나 Linux Docker 서버에서 자동 조회를 실행하고 브라우저로 관리합니다. Google Calendar를 연결하면 본인 계정의 사건 전용 캘린더에 기일이 반영됩니다.

[시놀로지 설치 안내](server/SYNOLOGY.md) · [Windows 설치 파일 받기](https://github.com/imueRoid/court-monitor/releases/latest/download/CourtMonitorPC-Setup.exe) · [최신 릴리스](https://github.com/imueRoid/court-monitor/releases/latest) · [Docker Hub 이미지](https://hub.docker.com/r/imueroid/court-monitor)

## 설치 경로

| 실행 환경 | 시작하기 |
| --- | --- |
| **Synology NAS** | Intel/AMD x86_64 NAS의 Container Manager에서 [시놀로지용 Compose 파일](https://raw.githubusercontent.com/imueRoid/court-monitor/main/compose.synology.yaml)을 프로젝트로 실행합니다. [시놀로지 설치 순서](server/SYNOLOGY.md#설치-순서) |
| **일반 Linux Docker 서버** | 저장소의 `compose.yaml`로 소스에서 빌드합니다. 기본 포트는 8080입니다. [Linux Docker 서버 안내](server/README.md) |
| **Windows PC** | Windows 10/11 x64용 독립 앱입니다. 자동 시작, 트레이 실행, 업데이트 알림을 지원합니다. [Windows 설치 및 빌드 안내](WINDOWS-PC.md) |

Synology에서는 컨테이너가 시작되면 `http://NAS-IP:7708`에 접속해 관리자 비밀번호를 정합니다. 이후 같은 주소를 열어 사건을 등록하거나 기존 Windows 조회 이력 JSON을 가져올 수 있습니다.

NAS 첫 설정에서는 변호사 실명도 등록합니다. 사건 등록의 조회용 당사자명은 법원 ‘나의 사건검색’에 필요한 값입니다. 사건 상세의 **대리인 정보**에서는 변호사 이름을 입력하면 법원 명단의 대리인과 법무법인 담당변호사를 확인합니다. 기존 설치는 사건 하나에서 이름을 저장한 뒤 **이 사건만** 또는 **전체 사건에서 확인**을 선택할 수 있습니다. 개별 이름이 저장된 다른 사건은 해당 이름으로 확인하고, 대리 관계를 확인하지 못한 사건에는 입력란을 계속 표시합니다.

기본 이름은 **설정 → 기본 변호사 이름**에서 수정할 수 있습니다. 저장한 이름으로 개별 이름이 없는 활성 사건을 다시 확인합니다.

종료된 사건의 법원 심급내용에서 상급 법원과 사건번호가 확인되면 항소심·항고심·상고심·재항고심을 등록하고 기일을 추적합니다. 자동 등록된 사건에서 해당 당사자의 대리인 명단이 확인되고 기본 변호사 이름이 그 명단에 없으면 **종료된 사건**으로 이동하고 조회를 멈춥니다. 기본 이름이나 대리인 정보가 확인되기 전에는 조회를 계속합니다. 이미 등록된 동일 사건의 설정과 Google Calendar에 반영된 일정은 유지됩니다.

## NAS 웹 화면에서 할 수 있는 일

- **사건 관리**에서 차회 기일이 빠른 순으로 사건을 확인하고 법원·사건번호·당사자명·판결 내용 등으로 검색합니다.
- 사건 상세를 열어 차회 기일의 시각·장소, 기일 사이 진행 내역과 최근 조회 결과를 확인합니다. 선고 전에는 **변론 진행중** 또는 **변론 종결됨**, 주문을 기다릴 때는 **주문 확인중**으로 표시됩니다.
- 판결 주문이나 종국결과가 확인되면 사건 목록의 **진행 중인 사건** 옆 **종료된 사건** 탭에서 볼 수 있습니다. 민사·행정의 **원고일부승** 같은 종국결과도 여기에 포함됩니다. 상세를 다시 열거나 **지금 확인**을 누르면 법원이 제공한 상소·확정 정보가 갱신됩니다.
- 자동 조회를 중지·재개하고, 사건 목록을 내보내거나 선택한 사건을 한꺼번에 관리할 수 있습니다.

### 업무 현황

- **변경사항**은 새 조회에서 확인한 기일 추가·변경·취소, 송달·제출, 주문·상소·확정을 기록합니다. 업데이트 후 감지된 변경을 유형별로 볼 수 있습니다.
- **기일 충돌**은 등록 사건의 시각을 캘린더 기본 일정 길이인 30분으로 비교합니다. 서로 다른 법원에 잡힌 기일에는 직접 저장한 최소 간격을 적용합니다. 기본값은 60분입니다.
- **오류·반영 대기**에서 조회 오류, 마지막 조회 성공 시각, Google Calendar에 반영할 일정과 동기화 오류를 확인합니다.
- 사건 상세의 **진행 내역**에서 송달·제출 기록을 고르거나 날짜와 문구로 검색할 수 있습니다. **기한 계산 근거**에는 자동 일정의 기준 날짜와 사용할 수 있는 법원 기록을 표시합니다. **심급별 사건 이력**에는 연결된 원심·상급심의 기일과 종국결과가 표시됩니다.

자동 조회는 NAS가 실행 중일 때 동작합니다. 활성 사건은 한국시간 09시·11시·14시·17시에 조회를 시작하며 선고일에는 설정에 따라 추가로 확인합니다. 주문이 확인된 사건도 법원에서 확정일이 나올 때까지 조회합니다. 사건·예약·로그인·Google 연결은 SQLite가 있는 데이터 볼륨에 저장됩니다.

## Google Calendar 연결

캘린더 연동은 선택 사항입니다. NAS의 기본 연결 방법은 **공통 인증 서버 사용**입니다. **설정 → Google Calendar 연결**에서 Google 계정으로 승인하면 됩니다. 자체 OAuth를 운영하려면 **내 Google Cloud 프로젝트 사용**을 선택하고 본인 NAS에 웹 OAuth JSON을 등록합니다. 기존 연결은 업데이트 후에도 유지됩니다. [시놀로지 안내의 Google 연결 절차](server/SYNOLOGY.md#google-calendar-연결)

- 법원 명단에서 확인된 대리인·변호인에게 도달한 보정명령·보정권고는 도달일로부터 7일 후 오전 8시에 제출 알림을 추가합니다. 대리 관계가 확인되지 않은 사건은 상세 화면의 **대리인 정보**에서 변호사 실명을 저장할 수 있습니다.
- 지난 기일부터 새 기일 전까지 상대방의 제출 서류가 확인되면 캘린더 기일 메모에 **상대측 준비서면 제출됨**을 표시합니다.
- 민사·형사 항소에서 등록한 쪽이 항소인이고 기록접수통지 도달일을 확인할 수 있을 때 **항소이유서 제출마감일** 일정을 한국 시간 오전 8시에 추가합니다. 2026~2027년 관공서 공휴일을 적용하며, 그 밖의 연도는 기한을 확인하라는 일정으로 표시합니다. 법원 송달 내역과 연장 결정에 기재된 기한을 확인하세요.
- 제1심 **항소 제기 마감일**도 한국 시간 오전 8시에 등록합니다. 민사·행정의 경우 등록한 쪽의 판결문 송달일에 2주를 더하고, 형사의 경우 판결 선고일에 7일을 더합니다. 민사·행정의 판결문 송달 확인은 종료된 사건 탭에서도 이어집니다. [민사소송법 제396조](https://www.law.go.kr/LSW/lsSideInfoP.do?docCls=jo&joBrNo=00&joNo=0396&lsiSeq=290113&urlMode=lsScJoRltInfoR) · [법원 형사 항소 안내](https://jifi.scourt.go.kr/foreigner/ko/html/proceedings/criminal/introduction_appellate.html)

## 기존 NAS 설치 업데이트

- **앱 업데이트**는 웹 화면의 **업데이트 적용**에서 실행합니다. 자동 적용이 켜져 있으면 컨테이너 시작 때도 호환 앱 업데이트를 확인합니다. 버전은 화면 상단의 프로그램 이름 옆에서 볼 수 있습니다.
- 프로그램 이름 옆의 버전을 누르면 변경 내역이 열립니다.
- **이미지 갱신**은 앱에 Docker 이미지 업데이트가 필요하다고 표시되거나 이전 Python 컨테이너에서 처음 Rust 버전으로 옮길 때 진행합니다. 기존 프로젝트와 `court_data` 볼륨을 사용합니다. [Docker 이미지 갱신과 데이터 백업](server/SYNOLOGY.md#업데이트와-백업)

## 소스와 파일 구조

| 경로 | 역할 |
| --- | --- |
| [`compose.synology.yaml`](compose.synology.yaml), [`compose.yaml`](compose.yaml) | Synology 공개 이미지 배포, Linux 로컬 빌드 |
| [`nas/`](nas/) | Rust 서버, 법원 조회, 예약, SQLite, Google Calendar 연동 |
| [`server/static/`](server/static/) | 웹 화면, 로그인, Google Calendar 설정 안내 |
| [`server/`](server/) | 서버 도구와 Python 호환 코드 |
| [`installer/`](installer/) | 독립 Windows 앱 설치 프로그램 구성 |
| [`scripts/`](scripts/), [`tests/`](tests/) | 배포 패키징과 자동 검사 |

[개발·빌드 안내](docs/DEVELOPMENT.md) · [기존 Windows 단일 사건 조회 도구](docs/windows-single-case.md) · [앱 아이콘 PNG](docs/assets/court-monitor-icon.png)
