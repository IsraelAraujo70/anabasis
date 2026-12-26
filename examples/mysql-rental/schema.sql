-- A shop that rents tools, on a database that was made long ago: text in two character sets,
-- '0000-00-00' for "never", INT(1) for yes and no, a MyISAM table, and one without a primary key.
SET NAMES utf8mb4;
SET SESSION sql_mode = '';

CREATE TABLE tool (
  id INT(11) NOT NULL AUTO_INCREMENT PRIMARY KEY,
  name VARCHAR(60) CHARACTER SET latin1 NOT NULL,
  daily_rate DECIMAL(10,2) NOT NULL,
  active INT(1) NOT NULL DEFAULT 1,
  retired_on DATE NOT NULL DEFAULT '0000-00-00'
) ENGINE=InnoDB DEFAULT CHARSET=latin1;

CREATE TABLE rental (
  id INT(11) NOT NULL AUTO_INCREMENT PRIMARY KEY,
  tool_id INT(11) NOT NULL,
  customer VARCHAR(80) CHARACTER SET utf8mb4 NOT NULL,
  days INT(11) NOT NULL,
  total DECIMAL(12,2) NOT NULL,
  rented_at DATETIME NOT NULL,
  returned_at DATETIME NOT NULL DEFAULT '0000-00-00 00:00:00',
  CONSTRAINT rental_tool FOREIGN KEY (tool_id) REFERENCES tool (id)
) ENGINE=InnoDB DEFAULT CHARSET=latin1;

CREATE TABLE visit (
  page VARCHAR(40) NOT NULL,
  tool_id INT(11) NOT NULL
) ENGINE=MyISAM DEFAULT CHARSET=latin1;

INSERT INTO tool (id, name, daily_rate, active, retired_on) VALUES
  (1, 'Furadeira de impacto', 1.15, 1, '0000-00-00'),
  (2, 'Serra tico-tico elétrica', 19.99, 1, '0000-00-00'),
  (3, 'Lixadeira', 8.00, 0, '2019-03-31');
ALTER TABLE rental AUTO_INCREMENT = 1000;
