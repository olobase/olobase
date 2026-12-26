"""The example graph the questions are about, as one batch (`POST /entities/batch`).

Everything in it is made up, so a model cannot answer from memory. It has the
cases that make queries hard: subclasses, places in places, several ranks,
qualifiers, sources, unknown and missing values, names that mean two things.
Changing it changes the right answers in questions.json.
"""

ENTITIES = []


def item(name, en, tr=None, de=None, about=None, aliases=(), **statements):
    labels = {k: v for k, v in (("en", en), ("tr", tr), ("de", de)) if v}
    e = {"id": f"_:{name}", "kind": "item", "labels": labels}
    if about:
        e["descriptions"] = {"en": about}
    if aliases:
        e["aliases"] = {"en": list(aliases)}
    e["statements"] = {
        p: [s if "value" in s and isinstance(s["value"], dict) else {"value": s} for s in (v if isinstance(v, list) else [v])]
        for p, v in statements.items()
    }
    ENTITIES.append(e)


def prop(key, datatype, en, tr, de):
    ENTITIES.append({"id": f"_:p_{key}", "kind": "property", "key": key, "datatype": datatype, "labels": {"en": en, "tr": tr, "de": de}})


def to(name):
    return {"type": "item", "value": f"_:{name}"}


def num(n, unit=None):
    return {"type": "quantity", "amount": str(n), **({"unit": f"_:{unit}"} if unit else {})}


def time(value):
    precision = {4: "year", 7: "month", 10: "day"}[len(value)]
    return {"type": "time", "value": value, "precision": precision, "calendar": "gregorian"}


def url(value):
    return {"type": "url", "value": value}


UNKNOWN, NONE = {"type": "somevalue"}, {"type": "novalue"}


def stmt(value, rank="normal", source=None, **qualifiers):
    s = {"value": value, "rank": rank}
    if qualifiers:
        s["qualifiers"] = {p: [v] for p, v in qualifiers.items()}
    if source:
        s["references"] = [{"stated_in": [to(source)]}]
    return s


# --- Properties ------------------------------------------------------------

prop("instance_of", "item", "instance of", "nedir", "ist ein")
prop("subclass_of", "item", "subclass of", "alt sınıfı", "Unterklasse von")
prop("located_in", "item", "located in", "bulunduğu yer", "liegt in")
prop("population", "quantity", "population", "nüfus", "Einwohnerzahl")
prop("point_in_time", "time", "point in time", "tarih", "Zeitpunkt")
prop("start_date", "time", "start date", "başlangıç tarihi", "Beginn")
prop("end_date", "time", "end date", "bitiş tarihi", "Ende")
prop("stated_in", "item", "stated in", "kaynak", "angegeben in")
prop("founded", "time", "founded", "kuruluş tarihi", "Gründungsdatum")
prop("floor_area", "quantity", "floor area", "kullanım alanı", "Nutzfläche")
prop("website", "url", "website", "web sitesi", "Website")
prop("occupation", "item", "occupation", "meslek", "Beruf")
prop("date_of_birth", "time", "date of birth", "doğum tarihi", "Geburtsdatum")
prop("place_of_birth", "item", "place of birth", "doğum yeri", "Geburtsort")
prop("date_of_death", "time", "date of death", "ölüm tarihi", "Todesdatum")
prop("author", "item", "author", "yazar", "Autor")
prop("publisher", "item", "publisher", "yayınevi", "Verlag")
prop("publication_date", "time", "publication date", "yayım tarihi", "Erscheinungsdatum")
prop("pages", "quantity", "number of pages", "sayfa sayısı", "Seitenzahl")
prop("isbn", "external_id", "ISBN", "ISBN", "ISBN")
prop("creator", "item", "creator", "yapan", "Urheber")
prop("created", "time", "date of creation", "yapım tarihi", "Entstehungsdatum")
prop("collection", "item", "collection", "koleksiyon", "Sammlung")
prop("participant", "item", "participant", "katılımcı", "Teilnehmer")
prop("role", "item", "role", "rol", "Rolle")
prop("visitors", "quantity", "number of visitors", "ziyaretçi sayısı", "Besucherzahl")

# --- Types, roles, units, sources ------------------------------------------

item("country", "country", "ülke", "Staat")
item("region", "region", "bölge", "Region")
item("city", "city", "şehir", "Stadt")
item("museum", "museum", "müze", "Museum")
item("art_museum", "art museum", "sanat müzesi", "Kunstmuseum", subclass_of=to("museum"))
item("human", "human", "insan", "Mensch")
item("book", "book", "kitap", "Buch")
item("painting", "painting", "tablo", "Gemälde")
item("publishing_house", "publishing house", "yayınevi", "Verlagshaus")
item("event", "event", "etkinlik", "Veranstaltung")
item("source", "statistical publication", "istatistik yayını", "statistische Veröffentlichung")
item("novelist", "novelist", "romancı", "Romanautor")
item("poet", "poet", "şair", "Lyriker")
item("painter", "painter", "ressam", "Maler")
item("composer", "composer", "besteci", "Komponist")
item("speaker", "speaker", "konuşmacı", "Redner")
item("conductor", "conductor", "orkestra şefi", "Dirigent")
item("square_metre", "square metre", "metrekare", "Quadratmeter")
item("census", "Census 2020", "2020 nüfus sayımı", "Volkszählung 2020", instance_of=to("source"))
item("yearbook", "Statistical Yearbook of Korsmark", instance_of=to("source"))

# --- Places ----------------------------------------------------------------

item("veldania", "Veldania", "Veldanya", "Veldanien", instance_of=to("country"))
item("korsmark", "Korsmark", "Korsmark", "Korsmark", instance_of=to("country"))
item("north", "North Veldania", "Kuzey Veldanya", "Nordveldanien", instance_of=to("region"), located_in=to("veldania"))
item("south", "South Veldania", "Güney Veldanya", "Südveldanien", instance_of=to("region"), located_in=to("veldania"))
item("lindholm", "Lindholm", about="port city in North Veldania", instance_of=to("city"), located_in=to("north"), founded=time("1204"),
     population=[stmt(num(410000), point_in_time=time("2010")),
                 stmt(num(452000), "preferred", "census", point_in_time=time("2020"))])
item("marrow_bay", "Marrow Bay", about="town on the northern coast", instance_of=to("city"), located_in=to("north"),
     population=stmt(num(88000), source="census", point_in_time=time("2020")))
item("estergard", "Estergard", about="city in South Veldania", instance_of=to("city"), located_in=to("south"), founded=time("1388"),
     population=[stmt(num(201000), point_in_time=time("2010")),
                 stmt(num(215300), "preferred", "census", point_in_time=time("2020"))])
item("talvira", "Talvira", instance_of=to("city"), located_in=to("south"), population=stmt(num(61200), point_in_time=time("2020")))
item("korsby", "Korsby", about="capital of Korsmark", instance_of=to("city"), located_in=to("korsmark"), founded=time("1651"),
     population=stmt(num(530000), source="yearbook", point_in_time=time("2020")))
item("nordlund", "Nordlund", instance_of=to("city"), located_in=to("korsmark"), population=stmt(UNKNOWN, source="yearbook"))

# --- Museums ---------------------------------------------------------------

item("city_museum", "Lindholm City Museum", "Lindholm Şehir Müzesi", "Stadtmuseum Lindholm", instance_of=to("museum"),
     located_in=to("lindholm"), founded=time("1891"), floor_area=num(5200, "square_metre"), website=url("https://citymuseum.example.org"))
item("glass_museum", "Museum of Glass", "Cam Müzesi", "Glasmuseum", instance_of=to("museum"),
     located_in=to("estergard"), founded=time("1974-05"), floor_area=num(2100, "square_metre"), website=NONE)
item("harbour_museum", "Harbour Museum", instance_of=to("museum"),
     located_in=to("marrow_bay"), founded=time("2003"), floor_area=num(900, "square_metre"), website=url("https://harbour.example.org"))
item("korsby_gallery", "Korsby Art Gallery", instance_of=to("art_museum"),
     located_in=to("korsby"), founded=time("1922"), floor_area=num(7400, "square_metre"))
item("national_gallery", "National Gallery of Veldania", instance_of=to("art_museum"),
     located_in=to("lindholm"), founded=time("1958-09-01"), floor_area=num(12500, "square_metre"), website=url("https://gallery.example.org"))

# --- People ----------------------------------------------------------------

item("solen", "Mira Solen", instance_of=to("human"), occupation=to("novelist"),
     date_of_birth=time("1921-03-14"), place_of_birth=to("lindholm"), date_of_death=time("1998-11-02"))
item("krane", "Tobias Krane", instance_of=to("human"), occupation=to("painter"),
     date_of_birth=time("1874"), place_of_birth=to("estergard"), date_of_death=time("1931"))
item("varga", "Elin Varga", instance_of=to("human"), occupation=[to("novelist"), to("painter")],
     date_of_birth=time("1958-07"), place_of_birth=to("korsby"))
# Shares his name with the city.
item("oskar", "Oskar Lindholm", aliases=["Lindholm"], about="composer", instance_of=to("human"), occupation=to("composer"),
     date_of_birth=time("1890-01-30"), place_of_birth=to("talvira"), date_of_death=UNKNOWN)
item("ferin", "Ayda Ferin", instance_of=to("human"), occupation=to("composer"),
     date_of_birth=time("1983-09-09"), place_of_birth=to("lindholm"))
item("bell", "Jonas Bell", aliases=["J. B. Harrow"], instance_of=to("human"), occupation=[to("poet"), to("novelist")],
     date_of_birth=time("1902"), place_of_birth=to("lindholm"), date_of_death=time("1971"))
item("orlu", "Sena Orlu", instance_of=to("human"), occupation=to("novelist"),
     date_of_birth=time("1975-05-21"), place_of_birth=to("marrow_bay"))

# --- Books -----------------------------------------------------------------

item("harbour_press", "Harbour Press", instance_of=to("publishing_house"), located_in=to("lindholm"), founded=time("1919"))
item("northlight", "Northlight", instance_of=to("publishing_house"), located_in=to("korsby"), founded=time("1987"))


def book(name, title, authors, date, pages, publisher, number):
    item(name, title, instance_of=to("book"), author=[to(a) for a in authors], publication_date=time(date), pages=num(pages),
         publisher=to(publisher), isbn={"type": "external_id", "value": number})


book("salt_road", "The Salt Road", ["solen"], "1952", 312, "harbour_press", "000-0-00-000101-0")
book("winter_ferries", "Winter Ferries", ["solen"], "1961-10", 248, "harbour_press", "000-0-00-000102-0")
book("lamp_keepers", "The Lamp Keepers", ["solen"], "1970", 275, "harbour_press", "000-0-00-000103-0")
book("letters", "Letters to Estergard", ["bell"], "1933", 190, "harbour_press", "000-0-00-000104-0")
book("low_tide", "Low Tide", ["bell"], "1947", 144, "harbour_press", "000-0-00-000105-0")
book("house_of_glass", "A House of Glass", ["varga"], "1994-03-01", 401, "northlight", "000-0-00-000201-0")
book("cartographer", "The Cartographer's Son", ["orlu"], "2011", 356, "northlight", "000-0-00-000202-0")
book("two_rivers", "Two Rivers", ["orlu", "varga"], "2019-09-12", 288, "northlight", "000-0-00-000203-0")

# --- Paintings -------------------------------------------------------------

item("dusk", "Harbour at Dusk", instance_of=to("painting"), creator=to("krane"), created=time("1902"),
     collection=[stmt(to("city_museum"), start_date=time("1905"), end_date=time("1958")),
                 stmt(to("national_gallery"), "preferred", start_date=time("1958"))])
item("glassblower", "The Glassblower", instance_of=to("painting"), creator=to("krane"), created=time("1910"), collection=to("glass_museum"))
item("blue_stairs", "Blue Stairs", instance_of=to("painting"), creator=to("varga"), created=time("1999"), collection=to("korsby_gallery"))
# Once thought to be by Krane; now its painter is unknown.
item("rower", "Portrait of a Rower", instance_of=to("painting"), created=time("1895"), collection=to("national_gallery"),
     creator=[stmt(to("krane"), "deprecated"), stmt(UNKNOWN)])

# --- Events ----------------------------------------------------------------

item("music_2023", "Lindholm Music Week 2023", instance_of=to("event"), located_in=to("lindholm"), visitors=num(18500),
     start_date=time("2023-06-10"), end_date=time("2023-06-17"),
     participant=[stmt(to("ferin"), role=to("conductor")), stmt(to("ried"), role=to("speaker"))])
item("ried", "Tomas Ried", instance_of=to("human"))
item("music_2024", "Lindholm Music Week 2024", instance_of=to("event"), located_in=to("lindholm"), visitors=num(21200),
     start_date=time("2024-06-08"), end_date=time("2024-06-15"), participant=stmt(to("ferin"), role=to("conductor")))
item("book_fair", "Estergard Book Fair 2024", instance_of=to("event"), located_in=to("estergard"), visitors=num(9400),
     start_date=time("2024-10-03"), end_date=time("2024-10-06"),
     participant=[stmt(to("orlu"), role=to("speaker")), stmt(to("varga"), role=to("speaker"))])
item("museum_night", "Korsby Night of Museums 2024", instance_of=to("event"), located_in=to("korsby"), visitors=num(40100),
     start_date=time("2024-05-18"), end_date=time("2024-05-18"))

SCHEMA_FIELDS = {
    "book": [("author", "item"), ("publisher", "item"), ("publication_date", "time"), ("pages", "quantity"), ("isbn", "external_id")],
    "museum": [("located_in", "item"), ("founded", "time"), ("floor_area", "quantity"), ("website", "url")],
}
for name, fields in SCHEMA_FIELDS.items():
    ENTITIES.append({"id": f"_:s_{name}", "kind": "schema", "key": name, "labels": {"en": name.capitalize()},
                     "applies_to": {"instance_of": [f"_:{name}"]}, "fields": [{"property": p, "type": t} for p, t in fields]})
