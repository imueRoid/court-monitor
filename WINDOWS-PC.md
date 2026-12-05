# 사건 일정 관리 · Windows PC

Windows 10/11 x64용 설치 파일입니다. **사건 일정 관리 PC**를 실행하면 기본 브라우저에서 PC 앱 화면이 열립니다. 업무 현황, 월간 달력, 사건 관리, 엑셀 가져오기와 자동 조회 설정을 NAS와 같은 화면에서 사용합니다. 법원 조회와 Google Calendar 전송은 이 PC에서 실행됩니다. [최신 Windows 설치 파일 받기](https://github.com/imueRoid/court-monitor/releases/latest/download/CourtMonitorPC-Setup.exe)

## 설치와 업데이트

1. 기존 앱을 쓰고 있다면 알림 영역의 앱 아이콘을 우클릭하고 **완전히 종료**를 누릅니다.
2. 설치 파일을 실행하고 시작 메뉴에서 **사건 일정 관리 PC**를 엽니다.
3. 첫 웹 화면에서 관리자 비밀번호와 담당 변호사 이름을 설정합니다. 이후에는 기존 로그인 화면으로 접속합니다.

이전 Windows 앱의 사건과 예약은 기존 데이터 폴더에서 이어서 사용합니다. 새 앱이 처음 기존 DB를 열기 전에 `cases-before-web.sqlite3`에 백업합니다. 같은 Windows 계정에서 연결했던 Google 캘린더와 인증정보도 이어서 사용합니다.

화면 상단의 버전 번호를 누르면 최근 변경 내역을 볼 수 있습니다. 이 기능을 처음 사용하는 기존 Windows 앱은 새 설치 파일을 한 번 실행해 업데이트를 지원하는 실행기를 설치합니다.

이후 새 버전 안내에서 **업데이트 적용**을 누르면 앱이 서버 실행 파일과 화면 파일을 내려받아 검증하고 다시 시작합니다. 새 버전이 시작되지 않으면 기존 버전으로 복귀합니다. 사건 DB, 설정, Google Calendar 연결은 기존 데이터 폴더에서 유지됩니다. 실행기나 Windows 런타임이 바뀐 경우에는 안내에 표시되는 **Windows 설치 파일 받기**를 사용합니다. [GitHub 릴리스](https://github.com/imueRoid/court-monitor/releases/latest)

## 실행과 접속

Windows 시작 메뉴나 알림 영역의 **사건 관리 열기**에서 앱을 엽니다. 브라우저 탭을 닫아도 알림 영역의 앱이 자동 조회와 캘린더 갱신을 계속합니다. **Windows 로그인 시 실행**을 켜면 로그인할 때 시작하며, **완전히 종료**를 누르면 조회도 멈춥니다. PC가 꺼져 있거나 절전 상태일 때는 조회를 기다렸다가 실행이 재개되면 이어서 처리합니다.

앱 주소는 `http://127.0.0.1:17861`이고 해당 PC에서만 열립니다. NAS와 Windows를 함께 사용한다면 각각 등록한 사건과 자동 조회 설정을 관리합니다. **사건 관리**의 가져오기와 내보내기로 등록 정보를 옮길 수 있습니다.

## Google Calendar 연결

### 공통 인증 서버 이용

1. **설정 → Google Calendar 연결**에서 **공통 인증 서버 사용**을 선택합니다. 새 설치의 기본값입니다.
2. **Google 계정 연결 → Google 승인 창 열기**를 누릅니다.
3. Google 계정을 선택하고 사건 전용 캘린더 권한을 승인합니다. 원래 화면에 **연결됨**이 표시되면 완료입니다.

공통 인증은 활성화된 공통 인증 서버를 통해 승인과 토큰 갱신을 처리합니다. 사건 일정은 PC에서 Google Calendar로 직접 전송합니다.

### 내 Google Cloud 프로젝트로 연결

1. Google Calendar API를 사용 설정하고 Google 인증 플랫폼에서 **웹 애플리케이션** OAuth 클라이언트를 만듭니다.
2. 승인된 리디렉션 URI에 `http://127.0.0.1:17861/oauth/google/callback`을 추가하고 JSON을 내려받습니다.
3. Windows 앱 설정에서 **내 Google Cloud 프로젝트 사용**을 선택하고 **OAuth JSON 등록**에서 파일을 선택합니다.
4. **Google 계정 연결**을 눌러 승인합니다. 테스트 중인 프로젝트라면 실제로 연결할 계정을 테스트 사용자로 추가합니다. [Google Cloud Console](https://console.cloud.google.com/)

## 데이터와 보안

사건과 설정은 `%LOCALAPPDATA%\CourtMonitorPC\cases.sqlite3`에 저장합니다. Google 인증정보는 Windows DPAPI로 현재 Windows 사용자에게 묶어 암호화합니다. 다른 PC나 Windows 계정으로 DB를 옮기면 Google 계정을 다시 연결해야 합니다. 백업할 때는 알림 영역에서 앱을 완전히 종료한 뒤 데이터 폴더를 복사합니다.

## 빌드

Rust MSVC 도구 체인과 Visual C++ Build Tools, Python 3.12, Inno Setup을 사용합니다.

```powershell
python -m pip install -r requirements-desktop.txt
cargo test --locked --manifest-path nas/Cargo.toml --bin court-monitor-windows
python build_windows.py --version 1.0.0
```

`dist/CourtMonitorPC/CourtMonitorPC.exe`가 생성됩니다. `ISCC.exe /DAppVersion=1.0.0 installer/windows.iss`를 실행하면 `dist/CourtMonitorPC-Setup.exe`를 만듭니다. 두 명령에 같은 버전 번호를 사용합니다. [Inno Setup](https://jrsoftware.org/isinfo.php)
