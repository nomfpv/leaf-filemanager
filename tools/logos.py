"""Fetches the pictures of leaf's "real icons" and writes their table (crates/rf-app/src/logos/table.rs).

  python tools/logos.py            (needs Pillow and the network; the pictures are kept in the repository)

One line per picture:  id | name | source | group | folder names | file extensions | whole file names
Sources: d: dashboard-icons (Apache-2.0), v: vscode-icons (CC BY-SA 4.0), f: Fluent UI System Color Icons (MIT), t: Flat Color Icons (MIT),
s: Simple Icons (CC0, drawn in the brand's colour), i: devicon (MIT), l: drawn for leaf (tools/logos/<name>.svg). A folder name is written in lower case without spaces or signs; `=` in front:
only the whole name counts (an everyday word), otherwise a longer name that starts with it does too (`Discord Canary`).
"""
import hashlib, io, json, os, re, sys, tempfile, urllib.request
from concurrent.futures import ThreadPoolExecutor
from PIL import Image

LIST = """
# servers and media
jellyfin | Jellyfin | d:jellyfin | server | jellyfin jelly
unraid | Unraid | l:unraid | server | unraid
docker | Docker | i:docker | server | docker =compose =stacks | | dockerfile docker-compose.yml docker-compose.yaml compose.yml compose.yaml .dockerignore
npm | Nginx Proxy Manager | d:nginx-proxy-manager | server | nginxproxymanager
nginx | nginx | d:nginx | server | nginx
openwrt | OpenWrt | d:openwrt | server | openwrt glinet =flint
adguard | AdGuard | d:adguard-home | server | adguard adguardhome
pihole | Pi-hole | d:pi-hole | server | pihole
plex | Plex | d:plex | server | plex
emby | Emby | d:emby | server | emby
kodi | Kodi | d:kodi | server | kodi
tdarr | Tdarr | d:tdarr | server | tdarr
sabnzbd | SABnzbd | d:sabnzbd | server | sabnzbd =sab | nzb
nzbget | NZBGet | d:nzbget | server | nzbget
qbittorrent | qBittorrent | d:qbittorrent | server | qbittorrent =qbit | torrent
transmission | Transmission | d:transmission | server | =transmission
deluge | Deluge | d:deluge | server | =deluge
radarr | Radarr | d:radarr | server | radarr
sonarr | Sonarr | d:sonarr | server | sonarr
lidarr | Lidarr | d:lidarr | server | lidarr
readarr | Readarr | d:readarr | server | readarr
prowlarr | Prowlarr | d:prowlarr | server | prowlarr
bazarr | Bazarr | d:bazarr | server | bazarr
overseerr | Overseerr | d:overseerr | server | overseerr
jellyseerr | Jellyseerr | d:jellyseerr | server | jellyseerr seerr
tautulli | Tautulli | d:tautulli | server | tautulli
flaresolverr | FlareSolverr | d:flaresolverr | server | flaresolverr
immich | Immich | d:immich | server | immich
nextcloud | Nextcloud | d:nextcloud | server | nextcloud
homeassistant | Home Assistant | d:home-assistant | server | homeassistant =hass hassio
portainer | Portainer | s:portainer | server | portainer
grafana | Grafana | d:grafana | server | grafana
prometheus | Prometheus | d:prometheus | server | prometheus
traefik | Traefik | d:traefik | server | traefik
caddy | Caddy | d:caddy | server | =caddy | | caddyfile
cloudflare | Cloudflare | d:cloudflare | server | cloudflare cloudflared
tailscale | Tailscale | d:tailscale | server | tailscale
wireguard | WireGuard | d:wireguard | server | wireguard =wg
mullvad | Mullvad VPN | d:mullvad | server | mullvad
netbird | NetBird | d:netbird | server | netbird
gluetun | Gluetun | d:gluetun | server | gluetun
authelia | Authelia | d:authelia | server | authelia
authentik | authentik | d:authentik | server | authentik
crowdsec | CrowdSec | d:crowdsec | server | crowdsec
uptimekuma | Uptime Kuma | d:uptime-kuma | server | uptimekuma
netdata | Netdata | d:netdata | server | netdata
homarr | Homarr | d:homarr | server | homarr
filebrowser | File Browser | d:filebrowser | server | filebrowser
syncthing | Syncthing | d:syncthing | server | syncthing .stfolder
duplicati | Duplicati | d:duplicati | server | duplicati
kopia | Kopia | d:kopia | server | kopia
paperless | Paperless | d:paperless | server | paperless
calibre | Calibre | d:calibre | server | calibre
kavita | Kavita | d:kavita | server | kavita
komga | Komga | d:komga | server | komga
audiobookshelf | Audiobookshelf | d:audiobookshelf | server | audiobookshelf
navidrome | Navidrome | d:navidrome | server | navidrome
mealie | Mealie | d:mealie | server | mealie
n8n | n8n | d:n8n | server | n8n
nodered | Node-RED | d:node-red | server | nodered
frigate | Frigate | d:frigate | server | frigate
pingvin | Pingvin Share | d:pingvin | server | pingvin pingvinshare
vaultwarden | Vaultwarden | d:vaultwarden | server | vaultwarden
bitwarden | Bitwarden | d:bitwarden | server | bitwarden
gitea | Gitea | d:gitea | server | gitea
synology | Synology | d:synology | server | synology diskstation
truenas | TrueNAS | d:truenas | server | truenas freenas
proxmox | Proxmox | d:proxmox | server | proxmox =pve
qnap | QNAP | d:qnap | server | qnap
opnsense | OPNsense | s:opnsense | server | opnsense
pfsense | pfSense | s:pfsense | server | pfsense
mikrotik | MikroTik | s:mikrotik | server | mikrotik routeros
ubiquiti | Ubiquiti | s:ubiquiti | server | ubiquiti unifi edgerouter
wordpress | WordPress | d:wordpress | server | wordpress
westerndigital | Western Digital | d:western-digital | server | westerndigital =wd wdblack wdblue wdred
# systems
windows | Windows | d:windows-11 | system | windows
linux | Linux | d:linux | system | linux
cachyos | CachyOS | d:cachyos-linux | system | cachyos
arch | Arch Linux | d:arch-linux | system | archlinux =arch
ubuntu | Ubuntu | d:ubuntu-linux | system | ubuntu
debian | Debian | d:debian-linux | system | debian | deb
fedora | Fedora | d:fedora | system | fedora | rpm
nixos | NixOS | d:nixos | system | nixos | nix
alpine | Alpine Linux | d:alpine-linux | system | alpinelinux =alpine
raspberry | Raspberry Pi | d:raspberry-pi | system | raspberrypi raspberry =rpi
apple | Apple | d:apple | system | =apple macbook =macos imac iphone ipad iloader
ipa | iOS app | d:apple | hidden | | ipa dmg pkg
android | Android | d:android | system | android | apk apks xapk aab
kde | KDE | s:kde | system | =kde =plasma
gnome | GNOME | s:gnome | system | =gnome
virtualbox | VirtualBox | d:virtualbox | system | virtualbox | vbox vdi ova ovf
vmware | VMware | d:vmware | system | vmware | vmdk vmx
# cloud and web
onedrive | OneDrive | d:microsoft-onedrive | app | onedrive
googledrive | Google Drive | d:google-drive | app | googledrive gdrive
dropbox | Dropbox | d:dropbox | app | dropbox
icloud | iCloud | d:icloud | app | icloud iclouddrive
protondrive | Proton Drive | d:proton-drive | app | protondrive
proton | Proton | d:proton | app | =proton
mega | MEGA | d:mega-nz | app | =mega megasync
pcloud | pCloud | d:pcloud | app | pcloud
google | Google | d:google | app | google
chrome | Chrome | d:google-chrome | app | chrome googlechrome
firefox | Firefox | d:firefox | app | firefox mozilla
floorp | Floorp | d:floorp | app | floorp
brave | Brave | d:brave | app | =brave bravesoftware bravebrowser
edge | Microsoft Edge | d:edge | app | =edge microsoftedge
opera | Opera | d:opera | app | =opera operagx
tor | Tor Browser | s:torbrowser | app | torbrowser =tor
thunderbird | Thunderbird | d:thunderbird | app | thunderbird
youtube | YouTube | d:youtube | app | youtube
tiktok | TikTok | d:tiktok | app | tiktok
instagram | Instagram | d:instagram | app | instagram
twitch | Twitch | d:twitch | app | twitch
reddit | Reddit | d:reddit | app | reddit
wikipedia | Wikipedia | d:wikipedia | app | wikipedia
# apps
discord | Discord | d:discord | app | discord
vencord | Vencord | s:vencord | app | vencord
betterdiscord | BetterDiscord | s:betterdiscord | app | betterdiscord
telegram | Telegram | d:telegram | app | telegram
whatsapp | WhatsApp | d:whatsapp | app | whatsapp
signal | Signal | d:signal | app | =signal =signaldesktop
teamspeak | TeamSpeak | d:teamspeak | app | teamspeak
spotify | Spotify | d:spotify | app | spotify spicetify
soundcloud | SoundCloud | d:soundcloud | app | soundcloud
obs | OBS Studio | s:obsstudio | app | obsstudio =obs
vlc | VLC | t:vlc | app | vlc videolan
mpv | mpv | s:mpv | app | =mpv mpvplayer
audacity | Audacity | d:audacity | app | audacity | aup aup3
handbrake | HandBrake | d:handbrake | app | handbrake
makemkv | MakeMKV | d:makemkv | app | makemkv
ffmpeg | FFmpeg | s:ffmpeg | app | ffmpeg
blender | Blender | d:blender | app | blender | blend blend1
adobe | Adobe | d:adobe | app | adobe
photoshop | Photoshop | i:photoshop | app | adobephotoshop photoshop | psd psb
aftereffects | After Effects | i:aftereffects | app | adobeaftereffects aftereffects =ae | aep aepx aet ffx
premiere | Premiere Pro | i:premierepro | app | adobepremierepro premierepro | prproj
illustrator | Illustrator | i:illustrator | app | adobeillustrator =illustrator | ai
cinema4d | Cinema 4D | s:cinema4d | app | cinema4d maxoncinema4d maxon | c4d
davinci | DaVinci Resolve | s:davinciresolve | app | davinciresolve | drp
figma | Figma | d:figma | app | figma | fig
gimp | GIMP | d:gimp | app | gimp | xcf
krita | Krita | s:krita | app | krita | kra
inkscape | Inkscape | s:inkscape | app | inkscape
autodesk | Autodesk | s:autodesk | app | autodesk fusion360
orcaslicer | OrcaSlicer | d:orcaslicer | app | orcaslicer | 3mf
notion | Notion | d:notion | app | =notion
obsidian | Obsidian | d:obsidian | app | obsidian .obsidian
anki | Anki | d:anki | app | =anki anki2 | apkg
office | Microsoft Office | d:microsoft-office | app | microsoftoffice =office
microsoft | Microsoft | d:microsoft | app | microsoft
libreoffice | LibreOffice | d:libreoffice | app | libreoffice
dia7zip | 7-Zip | d:7zip | app | 7zip
rustdesk | RustDesk | d:rustdesk | app | rustdesk
anydesk | AnyDesk | d:anydesk | app | anydesk
sunshine | Sunshine | d:sunshine | app | =sunshine
wireshark | Wireshark | d:wireshark | app | wireshark | pcap pcapng
openai | OpenAI | d:openai | app | openai chatgpt codex .codex
claude | Claude | s:claude | app | claude .claude | | claude.md
anthropic | Anthropic | d:anthropic | app | anthropic
gemini | Google Gemini | d:google-gemini | app | =gemini .gemini
mistral | Mistral | d:mistral-ai | app | mistral mistralai .vibe
copilot | GitHub Copilot | s:githubcopilot | app | =copilot .copilot githubcopilot
ollama | Ollama | d:ollama | app | ollama .ollama
lmstudio | LM Studio | s:lmstudio | app | lmstudio .lmstudio
comfyui | ComfyUI | d:comfyui | app | comfyui comfydesktop
huggingface | Hugging Face | d:hugging-face | app | huggingface | safetensors gguf
nvidia | NVIDIA | d:nvidia | app | nvidia nvidiacorporation
amd | AMD | d:amd | app | =amd =ati amdsoftwareinstaller
intel | Intel | s:intel | app | =intel
steelseries | SteelSeries | s:steelseries | app | steelseries
dji | DJI | s:dji | app | =dji djiassistant2
localsend | LocalSend | s:localsend | app | localsend
gnupg | GnuPG | s:gnuprivacyguard | app | gnupg gpg4win .gnupg | gpg asc
# games
steam | Steam | d:steam | game | steam
epicgames | Epic Games | d:epic-games | game | epicgames
battlenet | Battle.net | s:battledotnet | game | battlenet blizzard
overwatch | Overwatch | d:overwatch-2-icon | game | overwatch
ea | Electronic Arts | d:electronic-arts | game | electronicarts eagames eadesktop
ubisoft | Ubisoft | s:ubisoft | game | ubisoft uplay
rockstar | Rockstar Games | s:rockstargames | game | rockstargames =gta gta5 gta6 gtav gtavi grandtheftauto
riot | Riot Games | s:riotgames | game | riotgames riotclient riotvanguard
valorant | VALORANT | d:valorant-icon | game | valorant
leagueoflegends | League of Legends | d:league-of-legends-icon | game | leagueoflegends leaguetoolkit
minecraft | Minecraft | d:minecraft | game | minecraft .minecraft
curseforge | CurseForge | s:curseforge | game | curseforge
modrinth | Modrinth | d:modrinth | game | modrinth
roblox | Roblox | d:roblox-icon-light | game | roblox
playstation | PlayStation | d:playstation | game | playstation =ps1 =ps2 =ps3 =ps4 =ps5
xbox | Xbox | d:xbox | game | xbox
unity | Unity | d:unity | game | =unity unityhub | unity unitypackage
unreal | Unreal Engine | d:unreal-engine | game | unrealengine =ue4 =ue5 | uproject uasset
godot | Godot | d:godot | game | godot | godot tscn
# development
git | Git | d:git | dev | =git .git | | .gitignore .gitattributes .gitmodules .gitconfig
github | GitHub | d:github | dev | github .github
vscode | VS Code | d:vscode | dev | vscode .vscode microsoftvscode | code-workspace
visualstudio | Visual Studio | i:visualstudio | dev | visualstudio microsoftvisualstudio .vs | sln vcxproj csproj
jetbrains | JetBrains | s:jetbrains | dev | jetbrains .idea
androidstudio | Android Studio | s:androidstudio | dev | androidstudio
cursor | Cursor | s:cursor | dev | =cursor .cursor
zed | Zed | s:zedindustries | dev | =zed
python | Python | d:python | dev | python .venv =venv __pycache__ .venvs | py pyw pyc pyd ipynb whl | requirements.txt pyproject.toml
rust | Rust | v:file-type-rust | dev | =rust .cargo .rustup | rs | cargo.toml cargo.lock
nodejs | Node.js | d:nodejs | dev | nodejs nodemodules =node | mjs cjs | package.json package-lock.json .nvmrc
npmjs | npm | d:npm | dev | =npm npmcache .npm | | .npmrc
javascript | JavaScript | d:javascript | dev | =javascript =js | js
typescript | TypeScript | d:typescript | dev | =typescript =ts | ts cts | tsconfig.json
react | React | d:reactjs | dev | =react | jsx tsx
vue | Vue | d:vue-js | dev | =vue | vue
svelte | Svelte | d:svelte | dev | =svelte | svelte
html | HTML | d:html | dev | =html | html htm xhtml
css | CSS | d:css | dev | =css | css
sass | Sass | v:file-type-scss | dev | =scss | scss sass
go | Go | d:go | dev | =go =golang | go | go.mod go.sum
java | Java | d:java | dev | =java | java class jar
kotlin | Kotlin | d:kotlin | dev | =kotlin | kt kts
swift | Swift | d:swift | dev | =swift | swift
c | C | d:c | dev | | c
cheader | C header | v:file-type-cheader | hidden | | h hpp hxx
cpp | C++ | d:cpp | dev | =cpp | cpp cc cxx
csharp | C# | d:csharp | dev | =csharp | cs
dotnet | .NET | d:dotnet | dev | dotnet .dotnet microsoftnet
php | PHP | d:php | dev | =php | php
ruby | Ruby | d:ruby | dev | =ruby | rb
lua | Lua | d:lua | dev | =lua | lua luau
flutter | Flutter | d:flutter | dev | =flutter
dart | Dart | d:dart | dev | =dart | dart
r | R | v:file-type-r | dev | | r
matlab | MATLAB | d:matlab | dev | matlab | m mat
powershell | PowerShell | d:powershell | dev | powershell windowspowershell | ps1 psm1 psd1
bash | Bash | s:gnubash | dev | =bash | sh bash zsh
batch | Batch file | v:file-type-bat | hidden | | bat cmd
cmake | CMake | v:file-type-cmake | dev | cmake | cmake | cmakelists.txt
gradle | Gradle | v:file-type-gradle | dev | gradle .gradle | gradle
nuget | NuGet | v:file-type-nuget | dev | nuget .nuget | nupkg
postgres | PostgreSQL | d:postgresql | dev | postgresql postgres =pgdata pgsql
mysql | MySQL | i:mysql | dev | mysql
mariadb | MariaDB | d:mariadb | dev | mariadb
sqlite | SQLite | v:file-type-sqlite | dev | sqlite | sqlite sqlite3 db3
redis | Redis | d:redis | dev | redis
mongodb | MongoDB | d:mongodb | dev | mongodb
jupyter | Jupyter | d:jupyter | dev | jupyter
electron | Electron | d:electron | dev | electron
qt | Qt | s:qt | dev | =qt | ui qml
kubernetes | Kubernetes | d:kubernetes | dev | kubernetes =k8s .kube
# file types
word | Word document | d:microsoft-word | hidden | | doc docx docm dotx odt rtf
excel | Excel sheet | d:microsoft-excel | hidden | | xls xlsx xlsm xltx ods csv
powerpoint | PowerPoint slides | d:microsoft-powerpoint | hidden | | ppt pptx pptm potx odp
pdf | PDF | v:file-type-pdf2 | hidden | | pdf
json | JSON | v:file-type-json | hidden | | json jsonc json5 ndjson
yaml | YAML | v:file-type-yaml | hidden | | yml yaml
toml | TOML | v:file-type-toml | hidden | | toml
xml | XML | v:file-type-xml | hidden | | xml xaml xsd plist
markdown | Markdown | l:markdown | hidden | | md markdown mdx
sql | SQL | v:file-type-sql | hidden | | sql
ini | Configuration file | v:file-type-config | hidden | | ini cfg conf config env properties reg
logfile | Log file | v:file-type-log | hidden | | log
textfile | Text file | f:document-text-32 | hidden | | txt nfo
certfile | Certificate | f:certificate-32 | hidden | | pem crt cer pfx p12 key pub
fontfile | Font | v:file-type-font | hidden | | ttf otf woff woff2 ttc
zipfile | Archive | v:file-type-zip | hidden | | zip 7z rar tar gz xz zst bz2 tgz cab
imagefile | Picture | f:image-32 | hidden | | png jpg jpeg webp gif bmp tif tiff heic heif avif jxl ico raw dng cr2 nef arw exr tga dds
svgfile | SVG | v:file-type-svg | hidden | | svg
videofile | Video | f:video-32 | hidden | | mp4 mkv mov avi webm m4v wmv flv mpg mpeg m2ts mts
audiofile | Audio | t:audio-file | hidden | | mp3 wav flac ogg opus m4a aac wma aiff mid
subtitlefile | Subtitles | f:comment-32 | hidden | | srt ass vtt sub ssa
diskimage | Disc image | l:disc | hidden | | iso img
binaryfile | Program part | v:file-type-binary | hidden | | dll sys bin so dylib pdb lib obj o a
wasm | WebAssembly | v:file-type-wasm | hidden | | wasm
patchfile | Patch | v:file-type-patch | hidden | | patch diff
epub | Book | f:book-open-32 | hidden | | epub mobi azw3 cbz cbr
mailfile | Mail | f:mail-32 | hidden | | eml msg
database | Database | f:database-32 | symbol | =database =databases =db | db mdb accdb
# symbols (the ids of the hand-picked line icons)
folder | Folder | t:folder | symbol
film | Movies | t:film-reel | symbol | =film =films =filme =filmi =movie =movies =kino
tv | Series | l:tv | symbol | =serie =series =serien =show =shows =tv =tvshows =anime
clapperboard | Videos | t:clapperboard | symbol | =video =videos =clips
music | Music | t:music | symbol | =music =musik =songs
image | Pictures | f:image-32 | symbol | =photo =photos =foto =fotos =picture =pictures =bilder =images =screenshots =dcim
book | Books | f:book-32 | symbol | =book =books =ebooks =comics =manga
file-text | Documents | f:document-folder-24 | symbol | =document =documents =dokumente =docs
download | Downloads | f:arrow-square-down-32 | symbol | =download =downloads
archive | Backup | t:filing-cabinet | symbol | =backup =backups =archive =archiv =snapshots
hard-drive | Hard drive | l:hdd | symbol
ssd | SSD | l:ssd | symbol
usb | USB drive | l:usb | symbol
settings | Configuration | f:settings-32 | symbol | =config =conf =etc =settings .config
code | Projects | f:code-block-32 | symbol | =project =projects =projekte =repos =src =source =code =dev
globe | Website | f:globe-24 | symbol | =www =web =site =sites =website
dashboard | Dashboard | f:content-view-32 | symbol | =dashboard =dash
gamepad | Games | f:game-chat-20 | symbol | =game =games =spiele mygames savedgames
crosshair | Crosshair | t:binoculars | symbol
smartphone | Phone | f:phone-32 | symbol | =phone =handy sideload
bot | Bot | f:bot-24 | symbol | =bot =bots =ai =agents .agents
package | Apps | f:apps-32 | symbol | =apps programs programfiles =opt
key | Keys | f:lock-closed-32 | symbol | =keys =ssl =certs =secrets =zertifikate .ssh
users | People | f:people-32 | symbol | =users =benutzer =contacts
house | Home | f:home-32 | symbol | =home
star | Favorite | f:star-32 | symbol | =favorites
research | Research | f:library-32 | symbol | =uni =research =studium
logs | Logs | t:list | symbol | =log =logs
trash | Trash | t:full-trash | symbol | =trash =papierkorb recyclebin
tools | Tools | f:wrench-screwdriver-32 | symbol | =tools =bin =scripts =skripte
tests | Tests | f:clipboard-task-24 | symbol | =test =tests
cache | Cache | f:history-32 | symbol | =cache =tmp =temp .cache
cloud | Cloud | f:cloud-32 | symbol | =cloud
network | Network | f:wifi-24 | symbol | =network
todo | Download list | f:text-bullet-list-square-32 | symbol
# devices (hw-<kind of host>)
hw-server | Server | l:server | hidden
hw-nas | NAS | l:nas | hidden
hw-router | Router | l:router | hidden
hw-switch | Switch | l:switch | hidden
hw-ap | Access point | l:ap | hidden
hw-firewall | Firewall | l:firewall | hidden
hw-pc | PC | l:pc | hidden
hw-laptop | Laptop | f:laptop-32 | hidden
hw-phone | Phone | f:phone-32 | hidden
hw-printer | Printer | l:printer | hidden
hw-vm | VM | l:vm | hidden
hw-container | Container | l:container | hidden
hw-cloud | Cloud | f:cloud-32 | hidden
"""

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "crates", "rf-app")
OUT = os.path.join(ROOT, "assets", "logos")
UA = {"User-Agent": "Mozilla/5.0"}


CACHE = os.path.join(tempfile.gettempdir(), "leaf-logos")


def get(url, *others):
    """The file, kept in the temp folder: a second run asks for new pictures only."""
    kept = os.path.join(CACHE, hashlib.sha1(url.encode()).hexdigest())
    if os.path.exists(kept):
        return open(kept, "rb").read()
    for u in (url, *others):
        try:
            data = urllib.request.urlopen(urllib.request.Request(u, headers=UA), timeout=30).read()
            os.makedirs(CACHE, exist_ok=True)
            open(kept, "wb").write(data)
            return data
        except Exception as e:
            err = e
    raise RuntimeError(f"{url}: {err}")


def iconify(prefix, names):
    """{name: svg} of one collection, asked for in as few requests as the address length allows."""
    out = {}
    for i in range(0, len(names), 60):
        d = json.loads(get(f"https://api.iconify.design/{prefix}.json?icons=" + ",".join(names[i:i + 60])))
        for n, c in d["icons"].items():
            w, h = c.get("width", d.get("width", 16)), c.get("height", d.get("height", 16))
            x, y = c.get("left", 0), c.get("top", 0)
            out[n] = f'<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="{x} {y} {w} {h}">{c["body"]}</svg>'.encode()
    return out


def simple_hex():
    out = {}
    for i in json.loads(get("https://cdn.jsdelivr.net/npm/simple-icons@16.41.0/data/simple-icons.json")):
        out[i.get("slug") or re.sub(r"[^a-z0-9]", "", i["title"].lower().replace("+", "plus").replace(".", "dot"))] = i["hex"]
    return out


def dark(rgb):
    r, g, b = rgb
    return 0.299 * r + 0.587 * g + 0.114 * b < 62


def fetch(row):
    """-> (file name, bytes, one colour: painted in the theme's text colour)"""
    kind, name = row["src"].split(":", 1)
    if kind == "d":
        im = Image.open(io.BytesIO(get(f"https://cdn.jsdelivr.net/gh/homarr-labs/dashboard-icons@main/png/{name}.png", f"https://raw.githubusercontent.com/homarr-labs/dashboard-icons/main/png/{name}.png"))).convert("RGBA")
        im = im.crop(im.getbbox())
        side = max(im.size)
        sq = Image.new("RGBA", (side, side))
        sq.paste(im, ((side - im.width) // 2, (side - im.height) // 2))
        sq = sq.resize((96, 96), Image.LANCZOS)
        px = [p for p in sq.get_flattened_data() if p[3] > 200]
        one = bool(px) and sum(max(p[:3]) - min(p[:3]) < 40 and (dark(p[:3]) or min(p[:3]) > 225) for p in px) > 0.97 * len(px)
        both = one and any(dark(p[:3]) for p in px) and sum(min(p[:3]) > 225 for p in px) > 0.03 * len(px)
        b = io.BytesIO()
        sq.save(b, "PNG", optimize=True)
        return row["id"] + ".png", b.getvalue(), one and not both
    if kind == "s":
        svg = get(f"https://cdn.jsdelivr.net/npm/simple-icons@16.41.0/icons/{name}.svg").decode()
        h = HEX[name]
        return row["id"] + ".svg", svg.replace("<path ", f'<path fill="#{h}" ', 1).encode(), dark(bytes.fromhex(h))
    if kind == "l":
        return row["id"] + ".svg", open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "logos", name + ".svg"), "rb").read(), False
    if kind == "i":
        return row["id"] + ".svg", get(f"https://cdn.jsdelivr.net/gh/devicons/devicon@v2.17.0/icons/{name}/{name}-original.svg"), False
    svg = SETS[kind].get(name)
    if svg is None:
        raise RuntimeError("no such picture")
    return row["id"] + ".svg", svg, False


rows = []
for line in LIST.strip().splitlines():
    if line.startswith("#"):
        continue
    c = [x.strip() for x in line.split("|")] + [""] * 4
    rows.append(dict(id=c[0], name=c[1], src=c[2], group=c[3], words=c[4].split(), exts=c[5].split(), files=c[6].split()))
for key in ("id", "words", "exts", "files"):
    seen = {}
    for r in rows:
        for w in [r[key]] if key == "id" else r[key]:
            w = w.lstrip("=")
            if w in seen:
                sys.exit(f"{key} {w!r} is in {seen[w]} and {r['id']}")
            seen[w] = r["id"]
HEX = simple_hex()
SETS = {k: iconify(p, sorted({r["src"][2:] for r in rows if r["src"][0] == k})) for k, p in {"v": "vscode-icons", "f": "fluent-color", "t": "flat-color-icons"}.items()}
bad = []


def safe(r):
    try:
        return fetch(r)
    except Exception as e:
        bad.append(f"{r['id']} ({r['src']}): {e}")


with ThreadPoolExecutor(5) as ex:
    got = list(ex.map(safe, rows))
if bad:
    sys.exit("not fetched:\n" + "\n".join(bad))
os.makedirs(OUT, exist_ok=True)
for f in os.listdir(OUT):
    os.remove(os.path.join(OUT, f))
lst = lambda xs: "&[" + ", ".join(json.dumps(x) for x in xs) + "]"
out = ["// Written by tools/logos.py: change the list there.\n", "use super::{Group, Logo};\n\n", "#[rustfmt::skip]\npub const LOGOS: &[Logo] = &[\n"]
for r, (f, data, one) in zip(rows, got):
    open(os.path.join(OUT, f), "wb").write(data)
    out.append(f"    Logo {{ id: {json.dumps(r['id'])}, name: {json.dumps(r['name'])}, group: Group::{r['group'].capitalize()}, one_colour: {str(one).lower()}, folders: {lst(r['words'])}, exts: {lst(r['exts'])}, files: {lst(r['files'])}, file: {json.dumps(f)}, bytes: include_bytes!(\"../../assets/logos/{f}\") }},\n")
out.append("];\n")
open(os.path.join(ROOT, "src", "logos", "table.rs"), "w", encoding="utf-8", newline="\n").write("".join(out))
print(len(rows), "pictures,", sum(len(g[1]) for g in got) // 1024, "KB; one colour:", *[r["id"] for r, g in zip(rows, got) if g[2]])
