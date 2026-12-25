Type "CREATE TABLE users (id INT, env TEXT, age INT);"
Enter
Sleep 2s

Type "INSERT INTO users VALUES (1, 'ops', 30), (2, 'dev', 25);"
Enter
Sleep 2s

Type "INSERT INTO users VALUES (3, 'dev', NULL), (4, 'dev', 30);"
Enter
Sleep 2s

Type ".profile users 1"
