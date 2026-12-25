// Writes the listening history of your_spotify as one JSON object per line, for Groove.
// Only reads. Usage, with "mongo" as the name of the database container:
//
//   docker exec mongo mongosh --quiet your_spotify --eval "$(cat tools/your_spotify.js)" > your_spotify.jsonl
//
// If several people use the instance, put a name between the quotes:
var person = "";

(function () {
  var names = {};
  db.users.find().forEach(function (u) { names[String(u._id)] = u.username || String(u._id); });
  var owners = db.infos.distinct("owner").filter(function (o) {
    return !person || names[String(o)] === person;
  });
  if (owners.length !== 1) {
    var all = db.infos.distinct("owner").map(function (o) { return names[String(o)] || String(o); });
    throw new Error("Bitte oben im Skript bei person einen Namen eintragen: " + (all.join(", ") || "keine Einträge gefunden"));
  }
  var byId = function (collection) {
    var out = {};
    collection.find().forEach(function (x) { out[x.id] = x; });
    return out;
  };
  var tracks = byId(db.tracks), artists = byId(db.artists), albums = byId(db.albums);
  db.infos.find({ owner: owners[0] }).forEach(function (i) {
    var t = tracks[i.id] || {};
    print(JSON.stringify({
      played_at: i.played_at,
      duration_ms: Number(i.durationMs || t.duration_ms || 0),
      id: i.id,
      name: t.name || null,
      artists: (t.artists || i.artistIds || []).map(function (a) { return (artists[a] || {}).name; }).filter(Boolean),
      album: (albums[t.album || i.albumId] || {}).name || "",
    }));
  });
})();
