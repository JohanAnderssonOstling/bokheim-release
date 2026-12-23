#!/usr/bin/env python3
"""Prepare selected solo LibriVox recordings for external catalog delivery.

Read a reviewed selection JSON. Retain source pages and prepare a link-manifest.
Fetch metadata only. Do not write to the catalog or download audio.
"""
import argparse
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import re
import time
from urllib.parse import quote, urlsplit
from urllib.request import Request, urlopen
import uuid

from bs4 import BeautifulSoup


LANGUAGES = {'English': 'en', 'Spanish': 'es', 'German': 'de', 'Old English': 'ang'}
COMMA_GENRES = ('Myths, Legends & Fairy Tales', 'Suspense, Espionage, Political & Thrillers',
                'Art, Design & Architecture', 'Astronomy, Physics & Mechanics')


def write_json(path, value):
    temporary = path.with_suffix(path.suffix + '.partial')
    temporary.write_text(json.dumps(value, ensure_ascii=False, indent=2) + '\n')
    temporary.replace(path)


def clean(value):
    return ' '.join(value.split())


def fetch(url, path, delay):
    if path.exists():
        return path.read_bytes()
    for attempt in range(4):
        time.sleep(delay + attempt * 5)
        try:
            request = Request(url, headers={'User-Agent': 'bokheim-catalog'})
            with urlopen(request, timeout=90) as response:
                if urlsplit(response.url).hostname != 'librivox.org':
                    raise ValueError('Unexpected source redirect')
                raw = response.read()
            if not raw.strip():
                raise ValueError('Empty source response')
            temporary = path.with_suffix('.partial')
            temporary.write_bytes(raw)
            temporary.replace(path)
            return raw
        except Exception:
            if attempt == 3:
                raise


def credit(url, name, role):
    return {'contributor_id': str(uuid.uuid5(uuid.NAMESPACE_URL, url)),
            'name': clean(name), 'role': list(role.encode('ascii'))}


def prepare(selected, raw):
    soup = BeautifulSoup(raw, 'html.parser')
    area = soup.select_one('.page.book-page')
    title = area.select_one('h1') if area else None
    description = area.select_one('.description') if area else None
    identifiers = set(re.findall(r'https://librivox.org/rss/(\d+)', raw.decode('utf-8')))
    if title is None or description is None or len(identifiers) != 1:
        raise ValueError('Missing book title, description, or project ID')
    readers = {urlsplit(a['href']).path.rstrip('/').rsplit('/', 1)[-1]
               for a in soup.select('table.chapter-download a[href*="/reader/"]')}
    if readers != {str(selected['reader_id'])}:
        raise ValueError('Chapter credits do not confirm the selected solo reader: ' + str(readers))
    authors = selected['authors']
    page_authors = {urlsplit(a['href']).path.rstrip('/').rsplit('/', 1)[-1]
                    for a in area.select('.book-page-author a[href*="/author/"]')}
    if not authors or not {a['id'] for a in authors} <= page_authors:
        raise ValueError('Author credits differ from the selected listing')
    genres, language = [], None
    for paragraph in area.select('.book-page-genre'):
        text = paragraph.get_text(' ', strip=True)
        if text.startswith('Genre(s):'):
            value = text.split(':', 1)[1]
            for name in COMMA_GENRES:
                value = value.replace(name, name.replace(',', '\x1f'))
            genres = [clean(g.replace('\x1f', ',')) for g in value.split(',') if clean(g)]
        elif text.startswith('Language:'):
            language = clean(text.split(':', 1)[1])
    if language != selected['language'] or not genres:
        raise ValueError('Language differs or source genres are missing')
    keyword_node = area.select_one('.secondary_keywords_string')
    if keyword_node is None:
        keyword_node = area.select_one('.primary_keywords_string')
    keywords = []
    if keyword_node is not None:
        if keyword_node.select_one('.truncated-keywords') is not None:
            raise ValueError('Full source keywords are missing')
        text = re.sub(r'^\s*Keyword\(s\):\s*', '', keyword_node.get_text(' ', strip=True))
        keywords = [clean(part) for part in re.split(r'\s*\(\d+\)\s*,?\s*', text) if clean(part)]
    download = soup.select_one('a.book-download-btn[href*="archive.org/"]')
    if download is None:
        raise ValueError('External audiobook download URL is missing')
    download_url = download['href'].replace('http://', 'https://', 1).replace('https://www.archive.org/', 'https://archive.org/')
    parsed = urlsplit(download_url)
    if parsed.scheme != 'https' or parsed.hostname != 'archive.org' or parsed.username:
        raise ValueError('Unexpected audiobook download URL')
    download_url = quote(download_url, safe=':/?=&%+,@')
    duration = None
    for label in soup.select('dt'):
        if label.get_text(' ', strip=True) == 'Running Time:':
            value = label.find_next_sibling('dd').get_text(' ', strip=True)
            if re.fullmatch(r'(?:\d+:)?\d{1,2}:\d{2}', value):
                parts = value.split(':')
                hours, minutes, seconds = map(int, (['0'] if len(parts) == 2 else []) + parts)
                if minutes < 60 and seconds < 60:
                    duration = (hours * 3600 + minutes * 60 + seconds) * 1000
    if not duration:
        raise ValueError('Source recording duration is missing')
    contributors = [credit('https://librivox.org/author/' + a['id'], a['name'], 'aut') for a in authors]
    contributors.append(credit('https://librivox.org/reader/' + str(selected['reader_id']), selected['reader'], 'nrt'))
    subjects = [{'id': None, 'name': value, 'sort_name': None, 'source': 'librivox:' + kind,
                 'authority': None, 'code': None}
                for kind, values in [('genre', genres), ('keyword', keywords)] for value in dict.fromkeys(values)]
    summary = clean(description.get_text(' ', strip=True))
    if not summary:
        raise ValueError('Source description is empty')
    cover = area.select_one('.book-page-book-cover img[src]')
    return {'source': 'librivox.org', 'entry_id': identifiers.pop(), 'entry_url': selected['entry_url'],
            'license': 'public-domain-us', 'format': 'Mp3Folder', 'file_url': download_url, 'toc': [],
            'record': {'title': clean(title.get_text(' ', strip=True)), 'subtitle': None,
                       'contributors': contributors, 'description': summary,
                       'book': {'identifiers': [], 'publishers': ['LibriVox'], 'languages': [LANGUAGES[language]],
                                'year': None, 'subjects': subjects, 'collections': []}},
            'source_evidence': {'reader_id': str(selected['reader_id']), 'reader_name': selected['reader'],
                                'reader_url': 'https://librivox.org/reader/' + str(selected['reader_id']),
                                'genres': genres, 'keywords': keywords, 'language': language,
                                'description': summary, 'authors': authors, 'solo': True,
                                'audiobook_delivery': 'external_download', 'audiobook_download_url': download_url,
                                'audiobook_duration_ms': duration, 'cover_url': cover['src'] if cover else None,
                                'source_page_sha256': hashlib.sha256(raw).hexdigest()}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--selection', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--delay', type=float, default=2)
    args = parser.parse_args()
    if args.delay < 0:
        parser.error('Delay must be nonnegative')
    args.output.mkdir(parents=True, exist_ok=True)
    cache = args.output / 'pages'
    cache.mkdir(exist_ok=True)
    selected = json.loads(args.selection.read_text())
    entries, failures = [], []
    for index, selection in enumerate(selected, 1):
        url = selection['entry_url']
        parsed = urlsplit(url)
        if parsed.scheme != 'https' or parsed.hostname != 'librivox.org' or parsed.username:
            raise ValueError('Expected a LibriVox book page URL')
        page = cache / (parsed.path.strip('/') + '.html')
        try:
            raw = fetch(url, page, args.delay)
            entry = prepare(selection, raw)
            entries.append(entry)
            print(f"{index}/{len(selected)} prepared: {selection['reader']} — {entry['record']['title']}", flush=True)
        except Exception as error:
            failures.append({'url': url, 'reader': selection['reader'], 'error': str(error)})
            print(f'FAILED {index}/{len(selected)}: {url}: {error}', flush=True)
        write_json(args.output / 'manifest.json', entries)
        write_json(args.output / 'progress.json', {'selected': len(selected), 'processed': index,
                   'prepared': len(entries), 'failures': failures, 'complete': index == len(selected) and not failures,
                   'updated_at': datetime.now(timezone.utc).isoformat()})
    if failures:
        raise SystemExit('Some source records need review; see progress.json')


if __name__ == '__main__':
    main()
