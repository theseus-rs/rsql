Type "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL);"
Enter
Sleep 2s

Type "CREATE TABLE posts (id INTEGER PRIMARY KEY, uid INT REFERENCES users(id));"
Enter
Sleep 2s

Type ".schema"
Enter
Sleep 3s

Type ".schema users --json"
